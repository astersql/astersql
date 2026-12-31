# Copyright 2026 AsterSQL.
"""PG19 real DataGrip client workflow harness (Tasks 18–20).

Implements the three-layer observation & correlation model for DataGrip 2025.1.3
(build 251.26094.87) + pgJDBC 42.7.13 against PostgreSQL 18.6 reference and AsterSQL:
  - Layer 1 (Committed true metadata): independent connection inspecting
    information_schema.columns, table_constraints, and key_column_usage.
  - Layer 2 (Catalog response): authentic DataGrip catalog introspection SQL
    against pg_class, pg_attribute, pg_attrdef, pg_index, and pg_constraint,
    comparing logical identity (never hard-coding equal dynamic OIDs across endpoints).
  - Layer 3 (Real DataGrip UI evidence): writes a redacted handshake descriptor
    (datagrip_ui_session.json) and waits up to timeout_seconds for an external UI
    operator/tool completion marker referencing real screenshots, AX tree dumps,
    and full object paths for EVERY step. Missing or incomplete UI evidence ALWAYS
    fails closed and is NEVER treated as a pass.
"""
from __future__ import annotations

import argparse
import ctypes.util
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import struct
import subprocess
import sys
import time
from typing import Any
from urllib.parse import parse_qs, unquote, urlparse

sys.dont_write_bytecode = True

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from pg16_libpq_common import (  # noqa: E402
    CONNECTION_OK,
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PQTRANS_INERROR,
    PQTRANS_INTRANS,
    LibpqClient,
    observe,
)

TARGET_DATAGRIP_VERSION = "2025.1.3"
TARGET_DATAGRIP_BUILD = "251.26094.87"
TARGET_JDBC_VERSION = "42.7.13"
TARGET_JDBC_REFERENCE_SHA256 = (
    "6e0e4cc2d8cae902084f8a2b18728b073a6fd9d1f87c9d8bff8f298c18185b93"
)
TARGET_PG_REFERENCE_PREFIX = "18.6"
TARGET_PG_REFERENCE_VERSION_NUM = "180006"

VALID_CASES = ("add_column", "rename_column", "index_identity")

CASE_REQUIRED_STEPS: dict[str, tuple[str, ...]] = {
    "add_column": ("initial", "post_add"),
    "rename_column": ("initial", "post_add", "post_rename"),
    "index_identity": ("initial", "post_add", "post_rename"),
}

_TX_STATUS_LABELS = {
    0: "I",
    1: "A",
    2: "T",
    3: "E",
    4: "?",
}

_SENSITIVE_KEY_TOKENS = (
    "password",
    "passwd",
    "secret",
    "token",
    "dsn",
    "credential",
    "auth_data",
    "scram",
)

# Authentic DataGrip 2025.1.3 (build 251.26094.87) catalog introspection SQL
# matching pkg/server/testdata/cat14_58/requests.json (requests 37, 48, 49, 50, 51)
# and pkg/server/testdata/pg_datagrip/{1869280142,RetrieveColumns,1869280153,1869280154}.sql.
DG_SQL_TABLES = """\
select T.relkind as table_kind,
       T.relname as table_name,
       T.oid as table_id,
       T.xmin as table_state_number,
       false /* T.relhasoids */ as table_with_oids,
       T.reltablespace as tablespace_id,
       T.reloptions as options,
       T.relpersistence as persistence,
       (select pg_catalog.array_agg(inhparent::bigint order by inhseqno)::varchar from pg_catalog.pg_inherits where T.oid = inhrelid) as ancestors,
       (select pg_catalog.array_agg(inhrelid::bigint order by inhrelid)::varchar from pg_catalog.pg_inherits where T.oid = inhparent) as successors,
       T.relispartition /* false */ as is_partition,
       pg_catalog.pg_get_partkeydef(T.oid) /* null */ as partition_key,
       pg_catalog.pg_get_expr(T.relpartbound, T.oid) /* null */ as partition_expression,
       T.relam am_id,
       pg_catalog.pg_get_userbyid(T.relowner) as "owner"
from pg_catalog.pg_class T
where relnamespace = $1::oid
       and relkind in ('r', 'm', 'v', 'f', 'p')
order by table_kind, table_id"""

DG_SQL_COLUMNS = """\
with T as ( select
                  T.oid as table_id, T.relname as table_name
            from pg_catalog.pg_class T
            where T.relnamespace = $1::oid
              and T.relkind in ('r', 'm', 'v', 'f', 'p')
            )
select T.table_id,
       C.attnum as column_position,
       C.attname as column_name,
       C.xmin as column_state_number,
       C.atttypmod as type_mod,
       C.attndims as dimensions_number,
       pg_catalog.format_type(C.atttypid, C.atttypmod) as type_spec,
       C.atttypid as type_id,
       C.attnotnull as mandatory,
       pg_catalog.pg_get_expr(D.adbin, T.table_id) as column_default_expression,
       not C.attislocal as column_is_inherited,
       C.attfdwoptions as options,
       C.attisdropped as column_is_dropped,
       C.attidentity as identity_kind,
       C.attgenerated as generated
from T
  join pg_catalog.pg_attribute C on T.table_id = C.attrelid
  left join pg_catalog.pg_attrdef D on (C.attrelid, C.attnum) = (D.adrelid, D.adnum)
where attnum > 0
order by table_id, attnum"""

DG_SQL_INDEXES = """\
select tab.oid               table_id,
       tab.relkind           table_kind,
       ind_stor.relname      index_name,
       ind_head.indexrelid   index_id,
       ind_stor.xmin         state_number,
       ind_head.indisunique  is_unique,
       ind_head.indisprimary is_primary,
       ind_head.indnullsnotdistinct /* false */ nulls_not_distinct,
       pg_catalog.pg_get_expr(ind_head.indpred, ind_head.indrelid) as condition,
       (select pg_catalog.array_agg(inhparent::bigint order by inhseqno)::varchar from pg_catalog.pg_inherits where ind_stor.oid = inhrelid) as ancestors,
       ind_stor.reltablespace tablespace_id,
       opcmethod as access_method_id
from pg_catalog.pg_class tab
         join pg_catalog.pg_index ind_head
              on ind_head.indrelid = tab.oid
         join pg_catalog.pg_class ind_stor
              on tab.relnamespace = ind_stor.relnamespace and ind_stor.oid = ind_head.indexrelid
         left join pg_catalog.pg_opclass on pg_opclass.oid = ANY(indclass)
where tab.relnamespace = $1::oid
        and tab.relkind in ('r', 'm', 'v', 'p')
        and ind_stor.relkind in ('i', 'I')"""

DG_SQL_INDEX_COLUMNS = """\
select ind_head.indexrelid index_id,
       k col_idx,
       k <= indnkeyatts /* true */ in_key,
       ind_head.indkey[k-1] column_position,
       ind_head.indoption[k-1] column_options,
       ind_head.indcollation[k-1] /* null */ as collation,
       colln.nspname /* null */ as collation_schema,
       collname /* null */ as collation_str,
       ind_head.indclass[k-1] as opclass,
       case when opcdefault then null else opcn.nspname end as opclass_schema,
       case when opcdefault then null else opcname end as opclass_str,
       case
           when indexprs is null then null
           when ind_head.indkey[k-1] = 0 then chr(27) || pg_catalog.pg_get_indexdef(ind_head.indexrelid, k::int, true)
           else pg_catalog.pg_get_indexdef(ind_head.indexrelid, k::int, true)
       end as expression,
       amcanorder can_order
from pg_catalog.pg_index ind_head
         join pg_catalog.pg_class ind_stor
              on ind_stor.oid = ind_head.indexrelid
cross join unnest(ind_head.indkey) with ordinality u(u, k)
left join pg_catalog.pg_collation
on pg_collation.oid = ind_head.indcollation[k-1]
left join pg_catalog.pg_namespace colln on collnamespace = colln.oid
cross join pg_catalog.pg_indexam_has_property(ind_stor.relam, 'can_order') amcanorder
         left join pg_catalog.pg_opclass
                   on pg_opclass.oid = ind_head.indclass[k-1]
         left join pg_catalog.pg_namespace opcn on opcnamespace = opcn.oid
where ind_stor.relnamespace = $1::oid
  and ind_stor.relkind in ('i', 'I')
order by index_id, k"""

DG_SQL_CONSTRAINTS = """\
select T.oid table_id,
       relkind table_kind,
       C.oid::bigint con_id,
       C.xmin::varchar::bigint con_state_id,
       conname con_name,
       contype con_kind,
       conkey con_columns,
       conindid index_id,
       confrelid ref_table_id,
       condeferrable is_deferrable,
       condeferred is_init_deferred,
       confupdtype on_update,
       confdeltype on_delete,
       connoinherit no_inherit,
       pg_catalog.pg_get_expr(conbin, T.oid) /* consrc */ con_expression,
       confkey ref_columns,
       conexclop::int[] excl_operators,
       array(select unnest::regoper::varchar from unnest(conexclop)) excl_operators_str
from pg_catalog.pg_constraint C
         join pg_catalog.pg_class T
              on C.conrelid = T.oid
   where relkind in ('r', 'v', 'f', 'p')
     and relnamespace = $1::oid
     and contype in ('p', 'u', 'f', 'c', 'x')
     and connamespace = $2::oid"""


class PrerequisiteError(RuntimeError):
    """Missing required client, driver, libpq, or PG 18.6 reference prerequisite."""


class SignalInterrupt(BaseException):
    """Raised on SIGINT/SIGTERM so finally cleanup always runs."""

    def __init__(self, signum: int) -> None:
        super().__init__(f"received signal {signum}")
        self.signum = signum


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def sha256_file(path: Path) -> str | None:
    if not path.is_file():
        return None
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_conninfo_tokens(dsn: str) -> dict[str, str]:
    tokens: dict[str, str] = {}
    i = 0
    n = len(dsn)
    while i < n:
        while i < n and dsn[i].isspace():
            i += 1
        if i >= n:
            break
        key_start = i
        while i < n and dsn[i] != "=" and not dsn[i].isspace():
            i += 1
        key = dsn[key_start:i].strip().lower()
        while i < n and dsn[i].isspace():
            i += 1
        if i >= n or dsn[i] != "=":
            break
        i += 1
        while i < n and dsn[i].isspace():
            i += 1
        if i >= n:
            tokens[key] = ""
            break
        if dsn[i] == "'":
            i += 1
            chars: list[str] = []
            while i < n:
                ch = dsn[i]
                if ch == "\\" and i + 1 < n:
                    chars.append(dsn[i + 1])
                    i += 2
                elif ch == "'":
                    i += 1
                    break
                else:
                    chars.append(ch)
                    i += 1
            tokens[key] = "".join(chars)
        else:
            val_start = i
            while i < n and not dsn[i].isspace():
                i += 1
            tokens[key] = dsn[val_start:i]
    return tokens


def parse_dsn_public(dsn: str) -> dict[str, Any]:
    """Return redacted connection target fields without ever exposing password."""
    trimmed = dsn.strip()
    if trimmed.startswith(("postgres://", "postgresql://")):
        parsed = urlparse(trimmed)
        qs = parse_qs(parsed.query)
        return {
            "host": parsed.hostname or "127.0.0.1",
            "port": parsed.port or 5432,
            "database": unquote(parsed.path.lstrip("/")) or "postgres",
            "user": unquote(parsed.username) if parsed.username else None,
            "sslmode": qs.get("sslmode", [None])[0],
        }
    kv = parse_conninfo_tokens(trimmed)
    port_raw = kv.get("port", "5432")
    try:
        port_val: int | str = int(port_raw)
    except ValueError:
        port_val = port_raw
    return {
        "host": kv.get("host") or kv.get("hostaddr") or "127.0.0.1",
        "port": port_val,
        "database": kv.get("dbname") or "postgres",
        "user": kv.get("user"),
        "sslmode": kv.get("sslmode"),
    }


def extract_secrets_from_dsn(dsn: str) -> list[str]:
    secrets: list[str] = []
    trimmed = dsn.strip()
    if trimmed:
        secrets.append(trimmed)
    if trimmed.startswith(("postgres://", "postgresql://")):
        parsed = urlparse(trimmed)
        if parsed.password:
            secrets.append(parsed.password)
            decoded = unquote(parsed.password)
            if decoded:
                secrets.append(decoded)
    else:
        kv = parse_conninfo_tokens(trimmed)
        for k, v in kv.items():
            if any(tok in k for tok in ("pass", "secret", "token")) and v:
                secrets.append(v)
    return [s for s in secrets if s]


def redact_dsn(dsn: str) -> str:
    trimmed = dsn.strip()
    if trimmed.startswith(("postgres://", "postgresql://")):
        scheme_end = trimmed.find("://")
        rest = trimmed[scheme_end + 3 :]
        if "@" in rest:
            at = rest.index("@")
            return f"{trimmed[: scheme_end + 3]}<redacted>@{rest[at + 1 :]}"
        return trimmed
    kv = parse_conninfo_tokens(trimmed)
    parts: list[str] = []
    for k, v in kv.items():
        if any(tok in k for tok in ("pass", "secret", "token")):
            parts.append(f"{k}=<redacted>")
        else:
            parts.append(f"{k}={v}")
    return " ".join(parts)


def sanitize_value(value: Any, secrets: tuple[str, ...]) -> Any:
    if isinstance(value, dict):
        out: dict[str, Any] = {}
        for k, v in value.items():
            k_str = str(k)
            k_low = k_str.lower()
            if any(tok in k_low for tok in _SENSITIVE_KEY_TOKENS):
                if isinstance(v, str) and ("postgres://" in v or "postgresql://" in v or "=" in v):
                    out[k_str] = redact_dsn(v)
                else:
                    out[k_str] = "<redacted>"
            else:
                out[k_str] = sanitize_value(v, secrets)
        return out
    if isinstance(value, (list, tuple)):
        return [sanitize_value(item, secrets) for item in value]
    if isinstance(value, str):
        text = value
        for secret in secrets:
            if secret and secret in text:
                text = text.replace(secret, "<redacted>")
        return text
    return value


def write_json_fsync(path: Path, payload: Any, secrets: tuple[str, ...]) -> str:
    path.parent.mkdir(parents=True, exist_ok=True)
    clean = sanitize_value(payload, secrets)
    raw = (json.dumps(clean, indent=2, sort_keys=True) + "\n").encode("utf-8")
    tmp = path.with_suffix(path.suffix + ".tmp")
    with tmp.open("wb") as fh:
        fh.write(raw)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)
    return hashlib.sha256(raw).hexdigest()


def discover_libpq(config: dict[str, Any]) -> str:
    candidates: list[str] = []
    for raw in (config.get("libpq_path"), os.environ.get("PG_LIBPQ_LIBRARY")):
        if isinstance(raw, str) and raw.strip():
            candidates.append(raw.strip())

    pg_config_bins: list[str] = []
    runtime_path = config.get("runtime_path")
    if isinstance(runtime_path, str) and runtime_path.strip():
        rp = Path(runtime_path.strip())
        if rp.is_dir():
            for cand in (rp / "pg_config", rp / "bin" / "pg_config"):
                if cand.is_file():
                    pg_config_bins.append(str(cand))
        elif rp.name == "pg_config" and rp.is_file():
            pg_config_bins.append(str(rp))
    which_pg_config = shutil.which("pg_config")
    if which_pg_config:
        pg_config_bins.append(which_pg_config)

    for pg_cfg in pg_config_bins:
        try:
            proc = subprocess.run(
                [pg_cfg, "--libdir"],
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
            libdir = proc.stdout.strip()
            if proc.returncode == 0 and libdir:
                for name in ("libpq.dylib", "libpq.so.5", "libpq.so"):
                    candidates.append(str(Path(libdir) / name))
        except Exception:
            pass

    candidates.extend(
        [
            "/opt/homebrew/opt/postgresql@18/lib/libpq.dylib",
            "/opt/homebrew/opt/libpq/lib/libpq.dylib",
            "/opt/homebrew/lib/libpq.dylib",
            "/usr/local/opt/postgresql@18/lib/libpq.dylib",
            "/usr/local/opt/libpq/lib/libpq.dylib",
            "/usr/local/lib/libpq.dylib",
            "/Applications/Postgres.app/Contents/Versions/18/lib/libpq.dylib",
            "/Applications/Postgres.app/Contents/Versions/latest/lib/libpq.dylib",
            "/usr/lib/x86_64-linux-gnu/libpq.so.5",
            "/usr/lib/aarch64-linux-gnu/libpq.so.5",
            "/usr/lib64/libpq.so.5",
            "/usr/lib/libpq.so.5",
        ]
    )

    found_via_ctypes = ctypes.util.find_library("pq")
    if found_via_ctypes:
        candidates.append(found_via_ctypes)

    seen: set[str] = set()
    for cand in candidates:
        if cand in seen:
            continue
        seen.add(cand)
        if os.path.isabs(cand) and not os.path.exists(cand):
            continue
        try:
            LibpqClient(cand)
            return cand
        except OSError:
            continue

    raise PrerequisiteError(
        "unable to locate usable libpq shared library; set libpq_path in PG19_CONFIG or PG_LIBPQ_LIBRARY"
    )


def build_table_identifiers(case_slug: str, run_id: str) -> tuple[str, str]:
    short_case = {
        "add_column": "add",
        "rename_column": "ren",
        "index_identity": "idx",
    }[case_slug]
    cleaned = re.sub(r"[^a-z0-9_]", "_", run_id.lower())
    cleaned = re.sub(r"_+", "_", cleaned).strip("_") or "run"
    if len(cleaned) > 22:
        digest = hashlib.sha256(run_id.encode("utf-8")).hexdigest()[:6]
        cleaned = f"{cleaned[:15]}_{digest}"
    table_name = f"pg19_dg_{short_case}_{cleaned}"
    uniq_name = f"{table_name}_uq"
    assert len(uniq_name) <= 63, f"constraint name too long: {uniq_name}"
    return table_name, uniq_name


def parse_pg_bool(raw: Any) -> bool | None:
    if raw is None:
        return None
    if isinstance(raw, bool):
        return raw
    s = str(raw).strip().lower()
    if s in ("t", "true", "1", "yes"):
        return True
    if s in ("f", "false", "0", "no"):
        return False
    return None


def parse_pg_int_array(raw: str | None) -> list[int]:
    if raw is None:
        return []
    s = raw.strip()
    if s.startswith("{") and s.endswith("}"):
        inner = s[1:-1].strip()
        if not inner:
            return []
        return [int(part.strip()) for part in inner.split(",") if part.strip()]
    return [int(part) for part in s.split() if part]


def normalize_default_expr(raw: str | None) -> str | None:
    if raw is None:
        return None
    s = raw.strip()
    if not s:
        return None
    # Normalize PostgreSQL `'ready'::character varying` / `'ready'::varchar` / `'ready'`
    # while still keeping raw values in evidence JSONL.
    m = re.match(r"^'([^']*)'(?:::(?:character varying|varchar|text))?$", s)
    if m:
        return f"'{m.group(1)}'"
    return s


def normalize_type_spec(raw: str | None) -> str:
    if raw is None:
        return ""
    s = raw.strip().lower()
    s = re.sub(r"\s+", " ", s)
    if s in ("int4", "int", "integer"):
        return "integer"
    m = re.match(r"^(?:character varying|varchar)\s*\((\d+)\)$", s)
    if m:
        return f"character varying({m.group(1)})"
    return s


def detect_datagrip_installation(client_path: str | None) -> dict[str, Any]:
    info: dict[str, Any] = {
        "client_path": client_path,
        "exists": False,
        "detected_version": None,
        "detected_build": None,
        "matches_target": None,
    }
    if not client_path:
        return info
    p = Path(client_path)
    info["exists"] = p.exists()
    product_info_candidates: list[Path] = []
    if p.is_dir():
        product_info_candidates.extend(
            [
                p / "Contents" / "Resources" / "product-info.json",
                p / "product-info.json",
                p / "Resources" / "product-info.json",
            ]
        )
    elif p.is_file():
        product_info_candidates.extend(
            [
                p.parent.parent / "Resources" / "product-info.json",
                p.parent.parent / "product-info.json",
                p.parent / "product-info.json",
            ]
        )
    for cand in product_info_candidates:
        if cand.is_file():
            try:
                data = json.loads(cand.read_text(encoding="utf-8"))
                info["detected_version"] = data.get("version")
                info["detected_build"] = data.get("buildNumber")
                info["product_info_path"] = str(cand)
                break
            except Exception:
                pass
    if info["detected_version"] or info["detected_build"]:
        info["matches_target"] = (
            info["detected_version"] == TARGET_DATAGRIP_VERSION
            and info["detected_build"] == TARGET_DATAGRIP_BUILD
        )
    return info


def detect_jre_info(runtime_path: str | None) -> dict[str, Any]:
    info: dict[str, Any] = {
        "runtime_path": runtime_path,
        "exists": False,
        "java_version_output": None,
    }
    if not runtime_path:
        return info
    p = Path(runtime_path)
    info["exists"] = p.exists()
    java_bin = None
    if p.is_file():
        java_bin = p
    elif p.is_dir():
        for cand in (p / "bin" / "java", p / "Contents" / "Home" / "bin" / "java", p / "java"):
            if cand.is_file():
                java_bin = cand
                break
    if java_bin is not None:
        try:
            proc = subprocess.run(
                [str(java_bin), "-version"],
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
            combined = (proc.stderr or proc.stdout or "").strip()
            if combined:
                info["java_version_output"] = combined.splitlines()[:4]
        except Exception as err:
            info["java_version_error"] = str(err)
    return info


class EndpointSession:
    """Manages real libpq connections and per-SQL JSONL observation persistence for one side."""

    def __init__(
        self,
        side: str,
        dsn: str,
        pq: LibpqClient,
        evidence_dir: Path,
        run_id: str,
        case_id: str,
        secrets: tuple[str, ...],
    ) -> None:
        self.side = side
        self.dsn = dsn
        self.pq = pq
        self.evidence_dir = evidence_dir
        self.run_id = run_id
        self.case_id = case_id
        self.secrets = secrets
        self.jsonl_path = evidence_dir / f"{side}.jsonl"
        self.sql_order = 0
        self._connections: dict[str, Any] = {}

    def open_connection(self, role: str) -> Any:
        conn = self.pq.connect_dsn(self.dsn)
        if not conn or self.pq.status(conn) != CONNECTION_OK:
            diag = self.pq.error_message(conn) if conn else "PQconnectdb returned NULL"
            if conn:
                self.pq.finish(conn)
            raise RuntimeError(
                f"{self.side} ({role}) connection failed: {sanitize_value(diag, self.secrets)}"
            )
        self._connections[role] = conn
        # Fix session parameters: UTF8, UTC, public search_path.
        self.exec_simple(conn, role, "session_init", "SET TIME ZONE 'UTC'", expect_ok=True)
        self.exec_simple(conn, role, "session_init", "SET search_path TO public", expect_ok=True)
        return conn

    def get_connection(self, role: str) -> Any:
        conn = self._connections.get(role)
        if conn is None or self.pq.status(conn) != CONNECTION_OK:
            return self.open_connection(role)
        return conn

    def _append_record(self, record: dict[str, Any]) -> None:
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        clean = sanitize_value(record, self.secrets)
        line = json.dumps(clean, sort_keys=True) + "\n"
        with self.jsonl_path.open("a", encoding="utf-8") as fh:
            fh.write(line)
            fh.flush()
            os.fsync(fh.fileno())

    def exec_simple(
        self,
        conn: Any,
        role: str,
        phase: str,
        sql: str,
        *,
        expect_ok: bool = True,
    ) -> dict[str, Any]:
        self.sql_order += 1
        res = self.pq.exec_simple(conn, sql)
        obs = observe(self.pq, res)
        tx_code = self.pq.transaction_status(conn)
        tx_label = _TX_STATUS_LABELS.get(tx_code, "?")
        null_flags = [
            [cell is None for cell in row] for row in obs["rows_text"]
        ]
        record = {
            "timestamp": utc_now_iso(),
            "run_id": self.run_id,
            "case_id": self.case_id,
            "side": self.side,
            "role": role,
            "phase": phase,
            "sql_order": self.sql_order,
            "execution_mode": "simple",
            "sql": sql,
            "param_oids": [],
            "param_formats": [],
            "params_hex": [],
            "result_format": 0,
            "status": obs["status"],
            "sqlstate": obs["errors"].get("C") or None,
            "error_message": obs["errors"].get("M") or None,
            "tx_status": tx_label,
            "command_tag": obs["command"],
            "cmd_tuples": obs["cmd_tuples"],
            "fields": obs["fields"],
            "row_count": len(obs["rows_text"]),
            "rows_text": obs["rows_text"],
            "rows_hex": obs["rows"],
            "null_flags": null_flags,
        }
        self._append_record(record)
        if expect_ok and obs["status"] not in (PGRES_COMMAND_OK, PGRES_TUPLES_OK):
            raise RuntimeError(
                f"{self.side} {phase} failed (SQLSTATE={record['sqlstate']}): {record['error_message']}"
            )
        return record

    def exec_params(
        self,
        conn: Any,
        role: str,
        phase: str,
        sql: str,
        param_oids: list[int],
        param_values: list[str | bytes | None],
        param_formats: list[int],
        *,
        result_format: int = 0,
        expect_ok: bool = True,
    ) -> dict[str, Any]:
        self.sql_order += 1
        res = self.pq.exec_params(
            conn,
            sql,
            param_types=param_oids,
            param_values=param_values,
            param_formats=param_formats,
            result_format=result_format,
        )
        obs = observe(self.pq, res)
        tx_code = self.pq.transaction_status(conn)
        tx_label = _TX_STATUS_LABELS.get(tx_code, "?")
        params_hex: list[str | None] = []
        for pv in param_values:
            if pv is None:
                params_hex.append(None)
            elif isinstance(pv, bytes):
                params_hex.append(pv.hex())
            else:
                params_hex.append(pv.encode("utf-8").hex())
        null_flags = [
            [cell is None for cell in row] for row in obs["rows_text"]
        ]
        record = {
            "timestamp": utc_now_iso(),
            "run_id": self.run_id,
            "case_id": self.case_id,
            "side": self.side,
            "role": role,
            "phase": phase,
            "sql_order": self.sql_order,
            "execution_mode": "extended_exec_params",
            "sql": sql,
            "param_oids": list(param_oids),
            "param_formats": list(param_formats),
            "params_hex": params_hex,
            "result_format": result_format,
            "status": obs["status"],
            "sqlstate": obs["errors"].get("C") or None,
            "error_message": obs["errors"].get("M") or None,
            "tx_status": tx_label,
            "command_tag": obs["command"],
            "cmd_tuples": obs["cmd_tuples"],
            "fields": obs["fields"],
            "row_count": len(obs["rows_text"]),
            "rows_text": obs["rows_text"],
            "rows_hex": obs["rows"],
            "null_flags": null_flags,
        }
        self._append_record(record)
        if expect_ok and obs["status"] not in (PGRES_COMMAND_OK, PGRES_TUPLES_OK):
            raise RuntimeError(
                f"{self.side} {phase} failed (SQLSTATE={record['sqlstate']}): {record['error_message']}"
            )
        return record

    def rollback_live_transactions(self) -> list[str]:
        errors: list[str] = []
        for role, conn in list(self._connections.items()):
            if not conn:
                continue
            try:
                if self.pq.status(conn) == CONNECTION_OK:
                    tx = self.pq.transaction_status(conn)
                    if tx in (PQTRANS_INTRANS, PQTRANS_INERROR):
                        self.exec_simple(conn, role, "cleanup_rollback", "ROLLBACK", expect_ok=False)
            except Exception as err:
                errors.append(f"{self.side}.{role} rollback error: {err}")
        return errors

    def close_all(self) -> int:
        closed = 0
        for role, conn in list(self._connections.items()):
            if conn:
                try:
                    self.pq.finish(conn)
                    closed += 1
                except Exception:
                    pass
                self._connections[role] = None
        self._connections.clear()
        return closed

    def admin_drop_and_verify(self, table_name: str) -> dict[str, Any]:
        """Drop ONLY this run's table via an independent admin connection and verify disappearance."""
        report: dict[str, Any] = {
            "side": self.side,
            "table_name": table_name,
            "admin_connected": False,
            "drop_executed": False,
            "pg_class_remaining": None,
            "information_schema_remaining": None,
            "verified_gone": False,
            "errors": [],
        }
        admin_conn = None
        try:
            admin_conn = self.pq.connect_dsn(self.dsn)
            if not admin_conn or self.pq.status(admin_conn) != CONNECTION_OK:
                diag = (
                    self.pq.error_message(admin_conn)
                    if admin_conn
                    else "PQconnectdb returned NULL"
                )
                report["errors"].append(
                    f"independent admin connect failed: {sanitize_value(diag, self.secrets)}"
                )
                return report
            report["admin_connected"] = True
            self.exec_simple(
                admin_conn,
                "admin_cleanup",
                "cleanup_drop_table",
                f"DROP TABLE IF EXISTS public.{table_name}",
                expect_ok=True,
            )
            report["drop_executed"] = True

            pg_cls = self.exec_simple(
                admin_conn,
                "admin_cleanup",
                "cleanup_verify_pg_class",
                (
                    "SELECT count(*) FROM pg_catalog.pg_class c "
                    "JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
                    f"WHERE n.nspname = 'public' AND c.relname = '{table_name}'"
                ),
                expect_ok=True,
            )
            cls_count = int(pg_cls["rows_text"][0][0]) if pg_cls["rows_text"] else -1
            report["pg_class_remaining"] = cls_count

            info_tbl = self.exec_simple(
                admin_conn,
                "admin_cleanup",
                "cleanup_verify_information_schema",
                (
                    "SELECT count(*) FROM information_schema.tables "
                    f"WHERE table_schema = 'public' AND table_name = '{table_name}'"
                ),
                expect_ok=True,
            )
            info_count = int(info_tbl["rows_text"][0][0]) if info_tbl["rows_text"] else -1
            report["information_schema_remaining"] = info_count

            report["verified_gone"] = cls_count == 0 and info_count == 0
            if not report["verified_gone"]:
                report["errors"].append(
                    f"table public.{table_name} still present after DROP "
                    f"(pg_class={cls_count}, information_schema={info_count})"
                )
        except Exception as err:
            report["errors"].append(sanitize_value(str(err), self.secrets))
        finally:
            if admin_conn:
                try:
                    self.pq.finish(admin_conn)
                except Exception:
                    pass
        return report


def probe_server_identity(session: EndpointSession) -> dict[str, Any]:
    conn = session.get_connection("probe")
    ver = session.exec_simple(conn, "probe", "server_identity", "SELECT version()")
    srv_ver = session.exec_simple(conn, "probe", "server_identity", "SHOW server_version")
    srv_num = session.exec_simple(conn, "probe", "server_identity", "SHOW server_version_num")
    enc = session.exec_simple(conn, "probe", "server_identity", "SHOW server_encoding")
    tz = session.exec_simple(conn, "probe", "server_identity", "SHOW TimeZone")
    sp = session.exec_simple(conn, "probe", "server_identity", "SHOW search_path")
    iso = session.exec_simple(conn, "probe", "server_identity", "SHOW transaction_isolation")
    return {
        "version_full": ver["rows_text"][0][0] if ver["rows_text"] else None,
        "server_version": srv_ver["rows_text"][0][0] if srv_ver["rows_text"] else None,
        "server_version_num": srv_num["rows_text"][0][0] if srv_num["rows_text"] else None,
        "server_encoding": enc["rows_text"][0][0] if enc["rows_text"] else None,
        "timezone": tz["rows_text"][0][0] if tz["rows_text"] else None,
        "search_path": sp["rows_text"][0][0] if sp["rows_text"] else None,
        "transaction_isolation": iso["rows_text"][0][0] if iso["rows_text"] else None,
        "libpq_protocol_version": session.pq.protocol_version(conn),
        "libpq_server_version": session.pq.server_version(conn),
    }


def expected_schema_for_step(step: str, uniq_name: str) -> dict[str, Any]:
    if step == "initial":
        return {
            "columns": [
                {
                    "name": "id",
                    "ordinal_position": 1,
                    "type_spec": "integer",
                    "data_type": "integer",
                    "char_max_len": None,
                    "type_mod": -1,
                    "mandatory": True,
                    "default_norm": None,
                },
                {
                    "name": "note",
                    "ordinal_position": 2,
                    "type_spec": "character varying(30)",
                    "data_type": "character varying",
                    "char_max_len": 30,
                    "type_mod": 34,
                    "mandatory": False,
                    "default_norm": "'ready'",
                },
            ],
            "forbidden_columns": ["extra", "label"],
            "pk_columns": ["id"],
            "unique_constraint": uniq_name,
            "unique_columns": ["note", "id"],
        }
    if step == "post_add":
        return {
            "columns": [
                {
                    "name": "id",
                    "ordinal_position": 1,
                    "type_spec": "integer",
                    "data_type": "integer",
                    "char_max_len": None,
                    "type_mod": -1,
                    "mandatory": True,
                    "default_norm": None,
                },
                {
                    "name": "note",
                    "ordinal_position": 2,
                    "type_spec": "character varying(30)",
                    "data_type": "character varying",
                    "char_max_len": 30,
                    "type_mod": 34,
                    "mandatory": False,
                    "default_norm": "'ready'",
                },
                {
                    "name": "extra",
                    "ordinal_position": 3,
                    "type_spec": "integer",
                    "data_type": "integer",
                    "char_max_len": None,
                    "type_mod": -1,
                    "mandatory": False,
                    "default_norm": None,
                },
            ],
            "forbidden_columns": ["label"],
            "pk_columns": ["id"],
            "unique_constraint": uniq_name,
            "unique_columns": ["note", "id"],
        }
    if step == "post_rename":
        return {
            "columns": [
                {
                    "name": "id",
                    "ordinal_position": 1,
                    "type_spec": "integer",
                    "data_type": "integer",
                    "char_max_len": None,
                    "type_mod": -1,
                    "mandatory": True,
                    "default_norm": None,
                },
                {
                    "name": "label",
                    "ordinal_position": 2,
                    "type_spec": "character varying(30)",
                    "data_type": "character varying",
                    "char_max_len": 30,
                    "type_mod": 34,
                    "mandatory": False,
                    "default_norm": "'ready'",
                },
                {
                    "name": "extra",
                    "ordinal_position": 3,
                    "type_spec": "integer",
                    "data_type": "integer",
                    "char_max_len": None,
                    "type_mod": -1,
                    "mandatory": False,
                    "default_norm": None,
                },
            ],
            "forbidden_columns": ["note"],
            "pk_columns": ["id"],
            "unique_constraint": uniq_name,
            "unique_columns": ["label", "id"],
        }
    raise ValueError(f"unknown step: {step}")


def collect_layer1_metadata(
    session: EndpointSession,
    table_name: str,
    step: str,
) -> dict[str, Any]:
    """Layer 1: Inspect committed true metadata via an independent connection."""
    conn = session.get_connection("layer1_metadata")
    cols_rec = session.exec_simple(
        conn,
        "layer1_metadata",
        f"layer1_{step}_columns",
        (
            "SELECT column_name, ordinal_position, data_type, "
            "character_maximum_length, column_default, is_nullable, udt_name "
            "FROM information_schema.columns "
            f"WHERE table_schema = 'public' AND table_name = '{table_name}' "
            "ORDER BY ordinal_position"
        ),
    )
    cons_rec = session.exec_simple(
        conn,
        "layer1_metadata",
        f"layer1_{step}_table_constraints",
        (
            "SELECT constraint_name, constraint_type "
            "FROM information_schema.table_constraints "
            f"WHERE table_schema = 'public' AND table_name = '{table_name}' "
            "ORDER BY constraint_type, constraint_name"
        ),
    )
    kcu_rec = session.exec_simple(
        conn,
        "layer1_metadata",
        f"layer1_{step}_key_column_usage",
        (
            "SELECT constraint_name, column_name, ordinal_position "
            "FROM information_schema.key_column_usage "
            f"WHERE table_schema = 'public' AND table_name = '{table_name}' "
            "ORDER BY constraint_name, ordinal_position"
        ),
    )

    columns: list[dict[str, Any]] = []
    for row in cols_rec["rows_text"]:
        columns.append(
            {
                "name": row[0],
                "ordinal_position": int(row[1]) if row[1] is not None else None,
                "data_type": (row[2] or "").lower(),
                "char_max_len": int(row[3]) if row[3] is not None else None,
                "column_default_raw": row[4],
                "default_norm": normalize_default_expr(row[4]),
                "mandatory": (row[5] or "").upper() == "NO",
                "udt_name": row[6],
            }
        )

    kcu_by_con: dict[str, list[tuple[int, str]]] = {}
    for row in kcu_rec["rows_text"]:
        con_name, col_name, pos_raw = row[0], row[1], row[2]
        if con_name is None or col_name is None:
            continue
        kcu_by_con.setdefault(con_name, []).append((int(pos_raw or "0"), col_name))

    constraints: list[dict[str, Any]] = []
    pk_columns: list[str] = []
    unique_by_name: dict[str, list[str]] = {}
    for row in cons_rec["rows_text"]:
        con_name, con_type = row[0], (row[1] or "").upper()
        ordered_cols = [
            col for _pos, col in sorted(kcu_by_con.get(con_name or "", []), key=lambda x: x[0])
        ]
        constraints.append(
            {
                "name": con_name,
                "type": con_type,
                "columns": ordered_cols,
            }
        )
        if con_type == "PRIMARY KEY":
            pk_columns = ordered_cols
        elif con_type == "UNIQUE" and con_name:
            unique_by_name[con_name] = ordered_cols

    return {
        "step": step,
        "side": session.side,
        "columns": columns,
        "constraints": constraints,
        "pk_columns": pk_columns,
        "unique_by_name": unique_by_name,
    }


def collect_layer2_catalog(
    session: EndpointSession,
    table_name: str,
    step: str,
    binary_transfer: bool,
) -> dict[str, Any]:
    """Layer 2: Replay authentic DataGrip catalog introspection queries."""
    conn = session.get_connection("layer2_catalog")
    ns_rec = session.exec_simple(
        conn,
        "layer2_catalog",
        f"layer2_{step}_namespace",
        "SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = 'public'",
    )
    if not ns_rec["rows_text"] or ns_rec["rows_text"][0][0] is None:
        raise RuntimeError(f"{session.side}: pg_namespace missing 'public'")
    ns_oid = int(ns_rec["rows_text"][0][0])

    param_fmt = 1 if binary_transfer else 0
    ns_param: bytes | str = struct.pack("!q", ns_oid) if binary_transfer else str(ns_oid)

    tbl_rec = session.exec_params(
        conn,
        "layer2_catalog",
        f"layer2_{step}_tables",
        DG_SQL_TABLES,
        [20],
        [ns_param],
        [param_fmt],
    )
    col_rec = session.exec_params(
        conn,
        "layer2_catalog",
        f"layer2_{step}_columns",
        DG_SQL_COLUMNS,
        [20],
        [ns_param],
        [param_fmt],
    )
    idx_rec = session.exec_params(
        conn,
        "layer2_catalog",
        f"layer2_{step}_indexes",
        DG_SQL_INDEXES,
        [20],
        [ns_param],
        [param_fmt],
    )
    idx_col_rec = session.exec_params(
        conn,
        "layer2_catalog",
        f"layer2_{step}_index_columns",
        DG_SQL_INDEX_COLUMNS,
        [20],
        [ns_param],
        [param_fmt],
    )
    con_rec = session.exec_params(
        conn,
        "layer2_catalog",
        f"layer2_{step}_constraints",
        DG_SQL_CONSTRAINTS,
        [20, 20],
        [ns_param, ns_param],
        [param_fmt, param_fmt],
    )

    table_row = None
    for row in tbl_rec["rows_text"]:
        if row[1] == table_name:
            table_row = row
            break

    if table_row is None:
        return {
            "step": step,
            "side": session.side,
            "namespace_oid": ns_oid,
            "table_found": False,
            "reloid": None,
            "table_xmin": None,
            "columns": [],
            "attnum_to_name": {},
            "indexes": [],
            "constraints": [],
        }

    reloid = int(table_row[2])
    table_xmin = table_row[3]

    columns: list[dict[str, Any]] = []
    attnum_to_name: dict[int, str] = {}
    for row in col_rec["rows_text"]:
        if row[0] is None or int(row[0]) != reloid:
            continue
        is_dropped = parse_pg_bool(row[12])
        if is_dropped:
            continue
        attnum = int(row[1])
        col_name = row[2] or ""
        attnum_to_name[attnum] = col_name
        columns.append(
            {
                "attnum": attnum,
                "name": col_name,
                "xmin": row[3],
                "type_mod": int(row[4]) if row[4] is not None else None,
                "type_spec_raw": row[6],
                "type_spec": normalize_type_spec(row[6]),
                "type_id": int(row[7]) if row[7] is not None else None,
                "mandatory": bool(parse_pg_bool(row[8])),
                "default_raw": row[9],
                "default_norm": normalize_default_expr(row[9]),
                "is_dropped": bool(is_dropped),
            }
        )
    columns.sort(key=lambda c: c["attnum"])

    # Deduplicate index rows by index_id (left join on ANY(indclass) may yield
    # multiple rows for composite indexes on PostgreSQL).
    indexes_by_oid: dict[int, dict[str, Any]] = {}
    for row in idx_rec["rows_text"]:
        if row[0] is None or int(row[0]) != reloid:
            continue
        idx_oid = int(row[3])
        if idx_oid not in indexes_by_oid:
            indexes_by_oid[idx_oid] = {
                "index_oid": idx_oid,
                "name": row[2],
                "xmin": row[4],
                "is_unique": bool(parse_pg_bool(row[5])),
                "is_primary": bool(parse_pg_bool(row[6])),
                "key_attnums": [],
                "key_columns": [],
            }

    idx_col_entries: dict[int, list[tuple[int, int]]] = {}
    for row in idx_col_rec["rows_text"]:
        if row[0] is None:
            continue
        idx_oid = int(row[0])
        if idx_oid not in indexes_by_oid:
            continue
        col_idx = int(row[1])
        attnum = int(row[3])
        idx_col_entries.setdefault(idx_oid, []).append((col_idx, attnum))

    for idx_oid, idx_obj in indexes_by_oid.items():
        ordered = sorted(idx_col_entries.get(idx_oid, []), key=lambda item: item[0])
        idx_obj["key_attnums"] = [att for _k, att in ordered]
        idx_obj["key_columns"] = [attnum_to_name.get(att, f"<unknown_attnum:{att}>") for att in idx_obj["key_attnums"]]

    constraints: list[dict[str, Any]] = []
    for row in con_rec["rows_text"]:
        if row[0] is None or int(row[0]) != reloid:
            continue
        conkey = parse_pg_int_array(row[6])
        constraints.append(
            {
                "con_oid": int(row[2]) if row[2] is not None else None,
                "con_xmin": row[3],
                "name": row[4],
                "kind": row[5],
                "conkey_attnums": conkey,
                "columns": [attnum_to_name.get(att, f"<unknown_attnum:{att}>") for att in conkey],
                "index_oid": int(row[7]) if row[7] is not None else None,
            }
        )

    indexes = sorted(indexes_by_oid.values(), key=lambda x: (not x["is_primary"], x["name"] or ""))
    constraints.sort(key=lambda x: (x["kind"] or "", x["name"] or ""))

    return {
        "step": step,
        "side": session.side,
        "namespace_oid": ns_oid,
        "table_found": True,
        "reloid": reloid,
        "table_xmin": table_xmin,
        "columns": columns,
        "attnum_to_name": {str(k): v for k, v in sorted(attnum_to_name.items())},
        "indexes": indexes,
        "constraints": constraints,
    }


def validate_layer1_step(
    step: str,
    uniq_name: str,
    aster_meta: dict[str, Any],
    ref_meta: dict[str, Any],
) -> tuple[bool, int, list[str]]:
    expected = expected_schema_for_step(step, uniq_name)
    diffs: list[str] = []
    assertions = 0

    for label, obs in (("reference", ref_meta), ("aster", aster_meta)):
        cols = obs["columns"]
        names = [c["name"] for c in cols]
        exp_names = [c["name"] for c in expected["columns"]]
        assertions += 1
        if names != exp_names:
            diffs.append(f"layer1.{step}.{label}.columns: expected {exp_names}, got {names}")
        for forbidden in expected["forbidden_columns"]:
            assertions += 1
            if forbidden in names:
                diffs.append(f"layer1.{step}.{label}.forbidden_column_present: {forbidden}")
        by_name = {c["name"]: c for c in cols}
        for exp_col in expected["columns"]:
            actual = by_name.get(exp_col["name"])
            if actual is None:
                continue
            assertions += 4
            if actual["ordinal_position"] != exp_col["ordinal_position"]:
                diffs.append(
                    f"layer1.{step}.{label}.{exp_col['name']}.ordinal_position: "
                    f"expected {exp_col['ordinal_position']}, got {actual['ordinal_position']}"
                )
            if actual["data_type"] != exp_col["data_type"]:
                diffs.append(
                    f"layer1.{step}.{label}.{exp_col['name']}.data_type: "
                    f"expected {exp_col['data_type']}, got {actual['data_type']}"
                )
            if actual["char_max_len"] != exp_col["char_max_len"]:
                diffs.append(
                    f"layer1.{step}.{label}.{exp_col['name']}.char_max_len: "
                    f"expected {exp_col['char_max_len']}, got {actual['char_max_len']}"
                )
            if actual["default_norm"] != exp_col["default_norm"]:
                diffs.append(
                    f"layer1.{step}.{label}.{exp_col['name']}.default: "
                    f"expected {exp_col['default_norm']}, got {actual['default_norm']} (raw={actual['column_default_raw']!r})"
                )

        assertions += 2
        if obs["pk_columns"] != expected["pk_columns"]:
            diffs.append(
                f"layer1.{step}.{label}.pk_columns: expected {expected['pk_columns']}, got {obs['pk_columns']}"
            )
        uq_cols = obs["unique_by_name"].get(uniq_name)
        if uq_cols != expected["unique_columns"]:
            diffs.append(
                f"layer1.{step}.{label}.unique({uniq_name}): expected {expected['unique_columns']}, got {uq_cols}"
            )

    # Cross-endpoint logical parity (AsterSQL vs PG 18.6 reference)
    assertions += 2
    if aster_meta["pk_columns"] != ref_meta["pk_columns"]:
        diffs.append(
            f"layer1.{step}.parity.pk_columns: aster={aster_meta['pk_columns']} vs ref={ref_meta['pk_columns']}"
        )
    if aster_meta["unique_by_name"].get(uniq_name) != ref_meta["unique_by_name"].get(uniq_name):
        diffs.append(
            f"layer1.{step}.parity.unique: aster={aster_meta['unique_by_name'].get(uniq_name)} "
            f"vs ref={ref_meta['unique_by_name'].get(uniq_name)}"
        )

    return (len(diffs) == 0), assertions, diffs


def validate_layer2_step(
    step: str,
    uniq_name: str,
    aster_cat: dict[str, Any],
    ref_cat: dict[str, Any],
    initial_reloids: dict[str, int | None],
) -> tuple[bool, int, list[str]]:
    expected = expected_schema_for_step(step, uniq_name)
    diffs: list[str] = []
    assertions = 0

    for label, obs in (("reference", ref_cat), ("aster", aster_cat)):
        assertions += 1
        if not obs["table_found"] or obs["reloid"] is None:
            diffs.append(f"layer2.{step}.{label}: table missing from pg_class introspection")
            continue

        # Dynamic OID must stay stable across DDL steps within the same endpoint
        # (never comparing AsterSQL OID == PG reference OID).
        init_oid = initial_reloids.get(label)
        if init_oid is not None:
            assertions += 1
            if obs["reloid"] != init_oid:
                diffs.append(
                    f"layer2.{step}.{label}.reloid_changed: initial={init_oid}, current={obs['reloid']}"
                )

        cols = obs["columns"]
        names = [c["name"] for c in cols]
        exp_names = [c["name"] for c in expected["columns"]]
        assertions += 1
        if names != exp_names:
            diffs.append(f"layer2.{step}.{label}.columns: expected {exp_names}, got {names}")
        for forbidden in expected["forbidden_columns"]:
            assertions += 1
            if forbidden in names:
                diffs.append(f"layer2.{step}.{label}.forbidden_column_present: {forbidden}")

        by_name = {c["name"]: c for c in cols}
        for exp_col in expected["columns"]:
            actual = by_name.get(exp_col["name"])
            if actual is None:
                continue
            assertions += 5
            if actual["attnum"] != exp_col["ordinal_position"]:
                diffs.append(
                    f"layer2.{step}.{label}.{exp_col['name']}.attnum: "
                    f"expected {exp_col['ordinal_position']}, got {actual['attnum']}"
                )
            if actual["type_spec"] != exp_col["type_spec"]:
                diffs.append(
                    f"layer2.{step}.{label}.{exp_col['name']}.type_spec: "
                    f"expected {exp_col['type_spec']}, got {actual['type_spec']} (raw={actual['type_spec_raw']!r})"
                )
            if actual["type_mod"] != exp_col["type_mod"]:
                diffs.append(
                    f"layer2.{step}.{label}.{exp_col['name']}.type_mod: "
                    f"expected {exp_col['type_mod']}, got {actual['type_mod']}"
                )
            if actual["mandatory"] != exp_col["mandatory"]:
                diffs.append(
                    f"layer2.{step}.{label}.{exp_col['name']}.mandatory: "
                    f"expected {exp_col['mandatory']}, got {actual['mandatory']}"
                )
            if actual["default_norm"] != exp_col["default_norm"]:
                diffs.append(
                    f"layer2.{step}.{label}.{exp_col['name']}.default: "
                    f"expected {exp_col['default_norm']}, got {actual['default_norm']} (raw={actual['default_raw']!r})"
                )

        # Primary key constraint + index logical identity & column order
        pk_cons = [c for c in obs["constraints"] if c["kind"] == "p"]
        pk_idxs = [idx for idx in obs["indexes"] if idx["is_primary"]]
        assertions += 3
        if len(pk_cons) != 1:
            diffs.append(f"layer2.{step}.{label}.pk_constraint_count: expected 1, got {len(pk_cons)}")
        else:
            if pk_cons[0]["columns"] != expected["pk_columns"]:
                diffs.append(
                    f"layer2.{step}.{label}.pk_constraint_columns: "
                    f"expected {expected['pk_columns']}, got {pk_cons[0]['columns']}"
                )
        if len(pk_idxs) != 1:
            diffs.append(f"layer2.{step}.{label}.pk_index_count: expected 1, got {len(pk_idxs)}")
        else:
            if pk_idxs[0]["key_columns"] != expected["pk_columns"]:
                diffs.append(
                    f"layer2.{step}.{label}.pk_index_columns: "
                    f"expected {expected['pk_columns']}, got {pk_idxs[0]['key_columns']}"
                )
            if pk_cons and pk_cons[0]["index_oid"] != pk_idxs[0]["index_oid"]:
                diffs.append(
                    f"layer2.{step}.{label}.pk_conindid_mismatch: "
                    f"conindid={pk_cons[0]['index_oid']} vs index_oid={pk_idxs[0]['index_oid']}"
                )

        # Composite UNIQUE constraint + backing index logical identity & exact column order
        uq_cons = [c for c in obs["constraints"] if c["kind"] == "u" and c["name"] == uniq_name]
        uq_idxs = [idx for idx in obs["indexes"] if idx["name"] == uniq_name]
        assertions += 4
        if len(uq_cons) != 1:
            diffs.append(
                f"layer2.{step}.{label}.unique_constraint({uniq_name}): expected 1, got {len(uq_cons)}"
            )
        else:
            if uq_cons[0]["columns"] != expected["unique_columns"]:
                diffs.append(
                    f"layer2.{step}.{label}.unique_constraint_columns: "
                    f"expected {expected['unique_columns']}, got {uq_cons[0]['columns']}"
                )
        if len(uq_idxs) != 1:
            diffs.append(
                f"layer2.{step}.{label}.unique_index({uniq_name}): expected 1, got {len(uq_idxs)}"
            )
        else:
            if not uq_idxs[0]["is_unique"] or uq_idxs[0]["is_primary"]:
                diffs.append(
                    f"layer2.{step}.{label}.unique_index_flags: "
                    f"is_unique={uq_idxs[0]['is_unique']}, is_primary={uq_idxs[0]['is_primary']}"
                )
            if uq_idxs[0]["key_columns"] != expected["unique_columns"]:
                diffs.append(
                    f"layer2.{step}.{label}.unique_index_columns: "
                    f"expected {expected['unique_columns']}, got {uq_idxs[0]['key_columns']}"
                )
            if uq_cons and uq_cons[0]["index_oid"] != uq_idxs[0]["index_oid"]:
                diffs.append(
                    f"layer2.{step}.{label}.unique_conindid_mismatch: "
                    f"conindid={uq_cons[0]['index_oid']} vs index_oid={uq_idxs[0]['index_oid']}"
                )

    # Logical identity parity between AsterSQL and PG 18.6 reference
    if aster_cat["table_found"] and ref_cat["table_found"]:
        assertions += 2
        aster_logical_cols = [
            (c["attnum"], c["name"], c["type_spec"], c["type_mod"], c["mandatory"], c["default_norm"])
            for c in aster_cat["columns"]
        ]
        ref_logical_cols = [
            (c["attnum"], c["name"], c["type_spec"], c["type_mod"], c["mandatory"], c["default_norm"])
            for c in ref_cat["columns"]
        ]
        if aster_logical_cols != ref_logical_cols:
            diffs.append(
                f"layer2.{step}.logical_column_parity: aster={aster_logical_cols} vs ref={ref_logical_cols}"
            )
        if aster_cat["attnum_to_name"] != ref_cat["attnum_to_name"]:
            diffs.append(
                f"layer2.{step}.attnum_mapping_parity: "
                f"aster={aster_cat['attnum_to_name']} vs ref={ref_cat['attnum_to_name']}"
            )

    return (len(diffs) == 0), assertions, diffs


def _extract_ui_column_entry(raw: Any) -> dict[str, Any]:
    if isinstance(raw, str):
        return {"name": raw.strip(), "type": None, "default": None}
    if isinstance(raw, dict):
        return {
            "name": str(raw.get("name", "")).strip(),
            "type": raw.get("type") or raw.get("type_spec"),
            "default": raw.get("default") if "default" in raw else raw.get("column_default"),
            "nullable": raw.get("nullable"),
        }
    return {"name": "", "type": None, "default": None}


def evaluate_layer3_ui_evidence(
    case_slug: str,
    case_id: str,
    run_id: str,
    table_name: str,
    uniq_name: str,
    marker_path: Path,
    evidence_dir: Path,
    step_timeouts: list[str],
) -> tuple[dict[str, Any], int]:
    """Validate real DataGrip UI evidence marker. NEVER passes without real artifacts."""
    required_steps = CASE_REQUIRED_STEPS[case_slug]
    result: dict[str, Any] = {
        "marker_path": str(marker_path),
        "marker_present": False,
        "marker_valid": False,
        "same_ide_session": False,
        "restarted_ide": True,
        "cleared_cache": True,
        "recreated_datasource": True,
        "provenance_ok": False,
        "matches_catalog": False,
        "datasource_cleanup": None,
        "step_wait_timeouts": list(step_timeouts),
        "steps": {},
        "missing_or_invalid_reasons": [],
        "ui_mismatches": [],
    }
    assertions = 0

    if not marker_path.is_file():
        result["missing_or_invalid_reasons"].append(
            f"UI completion marker not found at {marker_path}; real DataGrip UI capture is required"
        )
        return result, assertions

    result["marker_present"] = True
    try:
        marker = json.loads(marker_path.read_text(encoding="utf-8"))
    except Exception as err:
        result["missing_or_invalid_reasons"].append(f"failed to parse UI marker JSON: {err}")
        return result, assertions

    if not isinstance(marker, dict):
        result["missing_or_invalid_reasons"].append("UI marker root must be a JSON object")
        return result, assertions

    assertions += 2
    if marker.get("case_id") != case_id:
        result["missing_or_invalid_reasons"].append(
            f"UI marker case_id mismatch: expected {case_id!r}, got {marker.get('case_id')!r}"
        )
    if marker.get("run_id") != run_id:
        result["missing_or_invalid_reasons"].append(
            f"UI marker run_id mismatch: expected {run_id!r}, got {marker.get('run_id')!r}"
        )

    prov = marker.get("datagrip_provenance")
    if not isinstance(prov, dict):
        result["missing_or_invalid_reasons"].append("UI marker missing 'datagrip_provenance' object")
    else:
        assertions += 6
        same_session = prov.get("same_ide_session") is True
        restarted_ide = prov.get("restarted_ide") is not False
        cleared_cache = prov.get("cleared_cache") is not False
        recreated_ds = prov.get("recreated_datasource") is not False
        result["same_ide_session"] = same_session
        result["restarted_ide"] = restarted_ide
        result["cleared_cache"] = cleared_cache
        result["recreated_datasource"] = recreated_ds
        result["datagrip_provenance"] = prov

        if not same_session or restarted_ide or cleared_cache or recreated_ds:
            result["missing_or_invalid_reasons"].append(
                "UI session continuity violated: same_ide_session must be true and "
                "restarted_ide/cleared_cache/recreated_datasource must all be false"
            )
        ide_ver = str(prov.get("ide_version") or "").strip()
        ide_bld = str(prov.get("ide_build") or "").strip()
        jdbc_ver = str(prov.get("jdbc_driver_version") or "").strip()
        if ide_ver != TARGET_DATAGRIP_VERSION or ide_bld != TARGET_DATAGRIP_BUILD:
            result["missing_or_invalid_reasons"].append(
                f"UI provenance IDE mismatch: expected {TARGET_DATAGRIP_VERSION}/{TARGET_DATAGRIP_BUILD}, "
                f"got {ide_ver!r}/{ide_bld!r}"
            )
        if jdbc_ver != TARGET_JDBC_VERSION:
            result["missing_or_invalid_reasons"].append(
                f"UI provenance JDBC mismatch: expected {TARGET_JDBC_VERSION}, got {jdbc_ver!r}"
            )
        result["provenance_ok"] = (
            same_session
            and not restarted_ide
            and not cleared_cache
            and not recreated_ds
            and ide_ver == TARGET_DATAGRIP_VERSION
            and ide_bld == TARGET_DATAGRIP_BUILD
            and jdbc_ver == TARGET_JDBC_VERSION
        )

    steps_raw = marker.get("steps")
    if not isinstance(steps_raw, dict):
        result["missing_or_invalid_reasons"].append("UI marker missing 'steps' object")
        return result, assertions

    seen_screenshots: set[str] = set()
    seen_ax_trees: set[str] = set()
    ui_mismatches: list[str] = []

    def resolve_artifact(raw_path: str) -> Path:
        p = Path(raw_path)
        if p.is_absolute():
            return p
        return (evidence_dir / p).resolve()

    for step in required_steps:
        entry = steps_raw.get(step)
        if not isinstance(entry, dict):
            result["missing_or_invalid_reasons"].append(
                f"UI marker missing required step capture {step!r} "
                "(intermediate and final refresh captures are mandatory)"
            )
            continue

        screenshot_raw = str(entry.get("screenshot_path") or "").strip()
        ax_tree_raw = str(entry.get("ax_tree_path") or "").strip()
        object_path = str(entry.get("object_path") or "").strip()
        captured_at = str(entry.get("captured_at") or "").strip()
        refresh_action = str(entry.get("refresh_action") or "").strip()

        ss_path = resolve_artifact(screenshot_raw) if screenshot_raw else None
        ax_path = resolve_artifact(ax_tree_raw) if ax_tree_raw else None
        ss_exists = bool(ss_path and ss_path.is_file() and ss_path.stat().st_size > 0)
        ax_exists = bool(ax_path and ax_path.is_file() and ax_path.stat().st_size > 0)
        ss_sha = sha256_file(ss_path) if ss_exists and ss_path else None
        ax_sha = sha256_file(ax_path) if ax_exists and ax_path else None

        step_record = {
            "captured_at": captured_at,
            "refresh_action": refresh_action,
            "object_path": object_path,
            "screenshot_path": str(ss_path) if ss_path else "",
            "screenshot_exists": ss_exists,
            "screenshot_sha256": ss_sha,
            "ax_tree_path": str(ax_path) if ax_path else "",
            "ax_tree_exists": ax_exists,
            "ax_tree_sha256": ax_sha,
            "observed_columns": entry.get("observed_columns"),
            "observed_keys": entry.get("observed_keys"),
            "observed_indexes": entry.get("observed_indexes"),
        }
        result["steps"][step] = step_record

        assertions += 5
        if not captured_at:
            result["missing_or_invalid_reasons"].append(f"UI step {step} missing captured_at")
        if step != "initial" and not refresh_action:
            result["missing_or_invalid_reasons"].append(
                f"UI step {step} missing refresh_action description"
            )
        if not ss_exists:
            result["missing_or_invalid_reasons"].append(
                f"UI step {step} screenshot_path missing or empty: {screenshot_raw!r}"
            )
        if not ax_exists:
            result["missing_or_invalid_reasons"].append(
                f"UI step {step} ax_tree_path missing or empty: {ax_tree_raw!r}"
            )
        if not object_path or "public" not in object_path or table_name not in object_path:
            result["missing_or_invalid_reasons"].append(
                f"UI step {step} object_path must contain full path with schema 'public' and table {table_name!r}, got {object_path!r}"
            )

        if ss_path:
            canon_ss = str(ss_path)
            if canon_ss in seen_screenshots:
                result["missing_or_invalid_reasons"].append(
                    f"UI step {step} reused screenshot_path {canon_ss}; each step requires an independent capture"
                )
            seen_screenshots.add(canon_ss)
        if ax_path:
            canon_ax = str(ax_path)
            if canon_ax in seen_ax_trees:
                result["missing_or_invalid_reasons"].append(
                    f"UI step {step} reused ax_tree_path {canon_ax}; each step requires an independent capture"
                )
            seen_ax_trees.add(canon_ax)

        # Compare UI-observed columns, keys, and indexes against expected schema for this step.
        expected = expected_schema_for_step(step, uniq_name)
        obs_cols_raw = entry.get("observed_columns")
        if not isinstance(obs_cols_raw, list) or not obs_cols_raw:
            result["missing_or_invalid_reasons"].append(
                f"UI step {step} missing non-empty observed_columns list"
            )
        else:
            parsed_cols = [_extract_ui_column_entry(c) for c in obs_cols_raw]
            ui_col_names = [c["name"] for c in parsed_cols]
            exp_col_names = [c["name"] for c in expected["columns"]]
            assertions += 2
            if ui_col_names != exp_col_names:
                ui_mismatches.append(
                    f"ui.{step}.columns: expected {exp_col_names}, got {ui_col_names}"
                )
            for forbidden in expected["forbidden_columns"]:
                assertions += 1
                if forbidden in ui_col_names:
                    ui_mismatches.append(
                        f"ui.{step}.stale_column_visible: {forbidden!r} still shown in UI"
                    )
            by_name = {c["name"]: c for c in parsed_cols}
            for exp_col in expected["columns"]:
                actual = by_name.get(exp_col["name"])
                if actual is None:
                    continue
                if actual["type"] is not None:
                    assertions += 1
                    norm_ui_type = normalize_type_spec(str(actual["type"]))
                    if norm_ui_type != exp_col["type_spec"]:
                        ui_mismatches.append(
                            f"ui.{step}.{exp_col['name']}.type: expected {exp_col['type_spec']}, got {actual['type']!r}"
                        )
                elif step == "post_rename" and exp_col["name"] == "label":
                    ui_mismatches.append(
                        "ui.post_rename.label.type missing (must preserve varchar(30) / character varying(30))"
                    )
                if exp_col["default_norm"] is not None:
                    assertions += 1
                    if actual["default"] is None:
                        ui_mismatches.append(
                            f"ui.{step}.{exp_col['name']}.default missing (expected {exp_col['default_norm']})"
                        )
                    elif normalize_default_expr(str(actual["default"])) != exp_col["default_norm"]:
                        ui_mismatches.append(
                            f"ui.{step}.{exp_col['name']}.default: expected {exp_col['default_norm']}, got {actual['default']!r}"
                        )

        obs_keys_raw = entry.get("observed_keys")
        obs_idxs_raw = entry.get("observed_indexes")
        if not isinstance(obs_keys_raw, list) or not isinstance(obs_idxs_raw, list):
            result["missing_or_invalid_reasons"].append(
                f"UI step {step} must include observed_keys and observed_indexes lists"
            )
        else:
            assertions += 2
            pk_key_ok = any(
                isinstance(k, dict)
                and str(k.get("kind", "")).lower() in ("primary", "primary key", "pk", "p")
                and list(k.get("columns") or []) == expected["pk_columns"]
                for k in obs_keys_raw
            )
            uq_key_ok = any(
                isinstance(k, dict)
                and str(k.get("kind", "")).lower() in ("unique", "unique key", "uq", "u")
                and k.get("name") == uniq_name
                and list(k.get("columns") or []) == expected["unique_columns"]
                for k in obs_keys_raw
            )
            if not pk_key_ok:
                ui_mismatches.append(
                    f"ui.{step}.keys: missing PRIMARY key on {expected['pk_columns']} in {obs_keys_raw!r}"
                )
            if not uq_key_ok:
                ui_mismatches.append(
                    f"ui.{step}.keys: missing UNIQUE key {uniq_name!r} on {expected['unique_columns']} in {obs_keys_raw!r}"
                )

            assertions += 2
            pk_idx_ok = any(
                isinstance(idx, dict)
                and bool(idx.get("primary"))
                and list(idx.get("columns") or []) == expected["pk_columns"]
                for idx in obs_idxs_raw
            )
            uq_idx_ok = any(
                isinstance(idx, dict)
                and idx.get("name") == uniq_name
                and bool(idx.get("unique"))
                and list(idx.get("columns") or []) == expected["unique_columns"]
                for idx in obs_idxs_raw
            )
            if not pk_idx_ok:
                ui_mismatches.append(
                    f"ui.{step}.indexes: missing PRIMARY index on {expected['pk_columns']} in {obs_idxs_raw!r}"
                )
            if not uq_idx_ok:
                ui_mismatches.append(
                    f"ui.{step}.indexes: missing UNIQUE index {uniq_name!r} on {expected['unique_columns']} in {obs_idxs_raw!r}"
                )

    if case_slug == "index_identity":
        ds_cleanup = marker.get("datasource_cleanup")
        result["datasource_cleanup"] = ds_cleanup
        assertions += 2
        if not isinstance(ds_cleanup, dict):
            result["missing_or_invalid_reasons"].append(
                "index_identity UI marker missing 'datasource_cleanup' verification object"
            )
        else:
            if ds_cleanup.get("config_restored") is not True:
                result["missing_or_invalid_reasons"].append(
                    "index_identity requires datasource_cleanup.config_restored == true"
                )
            if ds_cleanup.get("datasource_removed") is not True:
                result["missing_or_invalid_reasons"].append(
                    "index_identity requires datasource_cleanup.datasource_removed == true"
                )

    result["ui_mismatches"] = ui_mismatches
    result["marker_valid"] = len(result["missing_or_invalid_reasons"]) == 0
    result["matches_catalog"] = result["marker_valid"] and len(ui_mismatches) == 0
    return result, assertions


def write_ui_session_descriptor(
    session_path: Path,
    *,
    case_id: str,
    case_slug: str,
    run_id: str,
    backend: str,
    table_name: str,
    uniq_name: str,
    aster_public: dict[str, Any],
    ref_public: dict[str, Any],
    marker_path: Path,
    current_step: str,
    completed_steps: list[str],
    next_ddl: str | None,
    step_ack_path: Path | None,
    datagrip_settings: dict[str, Any],
    secrets: tuple[str, ...],
) -> None:
    payload = {
        "protocol_version": 1,
        "updated_at": utc_now_iso(),
        "case_id": case_id,
        "case_slug": case_slug,
        "run_id": run_id,
        "backend": backend,
        "target_client": {
            "ide": f"DataGrip {TARGET_DATAGRIP_VERSION}",
            "build": TARGET_DATAGRIP_BUILD,
            "jdbc_driver": TARGET_JDBC_VERSION,
            "settings": datagrip_settings,
        },
        "aster_target": aster_public,
        "reference_target": ref_public,
        "table": {
            "schema": "public",
            "name": table_name,
            "primary_key_columns": ["id"],
            "unique_constraint_name": uniq_name,
        },
        "required_steps": list(CASE_REQUIRED_STEPS[case_slug]),
        "current_step": current_step,
        "completed_steps": list(completed_steps),
        "next_ddl": next_ddl,
        "step_ack_path": str(step_ack_path) if step_ack_path else None,
        "marker_path": str(marker_path),
        "instructions": (
            "Connect DataGrip 2025.1.3 (build 251.26094.87, pgJDBC 42.7.13) to aster_target "
            "using a fresh isolated datasource without restarting IDE, clearing cache, or "
            "recreating the datasource between refreshes. Capture screenshot + AX tree + full "
            "object path for EVERY required step and write marker_path when complete."
        ),
    }
    write_json_fsync(session_path, payload, secrets)


def wait_for_file(paths: list[Path], deadline: float) -> Path | None:
    while True:
        for p in paths:
            if p.is_file() and p.stat().st_size > 0:
                return p
        now = time.monotonic()
        if now >= deadline:
            return None
        time.sleep(min(0.25, max(0.05, deadline - now)))


def run_case(case_slug: str) -> int:
    start_mono = time.monotonic()
    case_id = f"pg19_datagrip_{case_slug}"

    cfg_path_raw = os.environ.get("PG19_CONFIG")
    if not cfg_path_raw:
        sys.stderr.write("PG19_CONFIG environment variable is required\n")
        return 2
    cfg_path = Path(cfg_path_raw)
    if not cfg_path.is_file():
        sys.stderr.write("PG19_CONFIG path does not exist\n")
        return 2
    config = json.loads(cfg_path.read_text(encoding="utf-8"))

    reference_dsn = str(config["reference_dsn"])
    aster_dsn = str(config["aster_dsn"])
    evidence_dir = Path(str(config["evidence_dir"]))
    evidence_dir.mkdir(parents=True, exist_ok=True)
    run_id = str(config["run_id"])
    backend = str(config.get("backend") or os.environ.get("PG19_BACKEND") or "unknown")
    timeout_seconds = int(config.get("timeout_seconds", 60))
    cleanup_timeout_seconds = int(config.get("cleanup_timeout_seconds", 15))

    secrets_list = extract_secrets_from_dsn(reference_dsn) + extract_secrets_from_dsn(aster_dsn)
    secrets = tuple(sorted(set(secrets_list), key=len, reverse=True))

    table_name, uniq_name = build_table_identifiers(case_slug, run_id)
    aster_public = parse_dsn_public(aster_dsn)
    ref_public = parse_dsn_public(reference_dsn)

    marker_path_raw = config.get("datagrip_marker_path")
    marker_path = (
        Path(str(marker_path_raw))
        if isinstance(marker_path_raw, str) and marker_path_raw.strip()
        else evidence_dir / "datagrip_ui_done.json"
    )
    session_descriptor_path = evidence_dir / "datagrip_ui_session.json"

    step_handshake = bool(config.get("datagrip_step_handshake", True))
    prepare_threshold = int(config.get("jdbc_prepare_threshold", 5))
    binary_transfer = bool(config.get("jdbc_binary_transfer", True))
    datagrip_settings = {
        "schema_filter": str(config.get("datagrip_schema_filter", "public")),
        "auto_sync": bool(config.get("datagrip_auto_sync", False)),
        "initial_cache_state": str(
            config.get("datagrip_cache_state", "fresh_isolated_datasource_no_preloaded_table")
        ),
        "jdbc_prepare_threshold": prepare_threshold,
        "jdbc_binary_transfer": binary_transfer,
        "encoding": "UTF8",
        "timezone": "UTC",
        "search_path": "public",
        "autocommit": True,
        "isolation_level": "read committed",
        "step_handshake": step_handshake,
    }

    driver_path_raw = config.get("driver_path")
    driver_path = Path(str(driver_path_raw)) if isinstance(driver_path_raw, str) and driver_path_raw.strip() else None
    driver_sha = sha256_file(driver_path) if driver_path else None

    env_record: dict[str, Any] = {
        "captured_at": utc_now_iso(),
        "case_id": case_id,
        "case_slug": case_slug,
        "client_family": "datagrip",
        "run_id": run_id,
        "backend": backend,
        "storage": config.get("storage"),
        "authentication": config.get("authentication"),
        "timeout_seconds": timeout_seconds,
        "cleanup_timeout_seconds": cleanup_timeout_seconds,
        "table_name": table_name,
        "unique_constraint_name": uniq_name,
        "target_ide": {
            "name": "DataGrip",
            "version": TARGET_DATAGRIP_VERSION,
            "build": TARGET_DATAGRIP_BUILD,
            "installation": detect_datagrip_installation(config.get("client_path")),
        },
        "target_jdbc": {
            "version": TARGET_JDBC_VERSION,
            "driver_path": str(driver_path) if driver_path else None,
            "driver_exists": bool(driver_path and driver_path.is_file()),
            "driver_sha256": driver_sha,
            "reference_sha256": TARGET_JDBC_REFERENCE_SHA256,
            "driver_sha256_matches_reference": (
                driver_sha == TARGET_JDBC_REFERENCE_SHA256 if driver_sha else None
            ),
        },
        "host_os": {
            "platform": platform.platform(),
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "python_version": platform.python_version(),
        },
        "jre": detect_jre_info(config.get("runtime_path")),
        "datagrip_settings": datagrip_settings,
        "endpoints_redacted": {
            "aster": aster_public,
            "reference": ref_public,
        },
        "libpq": {"path": None, "version": None},
        "reference_server": None,
        "aster_server": None,
        "reference_version_diagnostic": None,
    }

    def _on_signal(signum: int, _frame: Any) -> None:
        raise SignalInterrupt(signum)

    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)

    ref_session: EndpointSession | None = None
    aster_session: EndpointSession | None = None

    primary_error: str | None = None
    cleanup_errors: list[str] = []
    cleanup_ok = False
    fault_layer = "environment_or_prerequisite_error"
    passed = False
    ui_evidence_verified = False
    assertions = 0
    had_exception = False
    had_timeout = False

    layer1_steps: dict[str, Any] = {}
    layer2_steps: dict[str, Any] = {}
    layer1_diffs: list[str] = []
    layer2_diffs: list[str] = []
    oid_mapping: dict[str, Any] = {"reference": {}, "aster": {}}
    initial_reloids: dict[str, int | None] = {"reference": None, "aster": None}
    layer3_report: dict[str, Any] = {}
    step_timeouts: list[str] = []
    cleanup_report: dict[str, Any] = {
        "table_name": table_name,
        "rollback_errors": [],
        "reference": None,
        "aster": None,
        "connections_closed": {"reference": 0, "aster": 0},
        "cleanup_ok": False,
    }

    # Reserve margin inside timeout_seconds so cleanup + evidence persistence always complete
    # before the Rust harness kills the child process.
    cleanup_margin = max(5, min(cleanup_timeout_seconds, max(5, timeout_seconds // 4)))
    ui_wait_cap = config.get("datagrip_ui_wait_seconds")
    if isinstance(ui_wait_cap, (int, float)) and ui_wait_cap > 0:
        overall_ui_budget = min(float(ui_wait_cap), max(1.0, float(timeout_seconds - cleanup_margin)))
    else:
        overall_ui_budget = max(1.0, float(timeout_seconds - cleanup_margin))
    overall_ui_deadline = start_mono + overall_ui_budget

    try:
        libpq_path = discover_libpq(config)
        pq = LibpqClient(libpq_path)
        env_record["libpq"] = {"path": libpq_path, "version": pq.lib_version()}

        ref_session = EndpointSession(
            "reference", reference_dsn, pq, evidence_dir, run_id, case_id, secrets
        )
        aster_session = EndpointSession(
            "aster", aster_dsn, pq, evidence_dir, run_id, case_id, secrets
        )

        ref_id = probe_server_identity(ref_session)
        aster_id = probe_server_identity(aster_session)
        env_record["reference_server"] = ref_id
        env_record["aster_server"] = aster_id

        ref_ver_str = str(ref_id.get("server_version") or "")
        ref_ver_num = str(ref_id.get("server_version_num") or "")
        is_pg186 = (
            ref_ver_str.startswith(TARGET_PG_REFERENCE_PREFIX)
            or ref_ver_num == TARGET_PG_REFERENCE_VERSION_NUM
        )
        if not is_pg186:
            env_record["reference_version_diagnostic"] = (
                f"PostgreSQL reference is {ref_ver_str!r} (num={ref_ver_num!r}), "
                f"not required target PostgreSQL {TARGET_PG_REFERENCE_PREFIX}; "
                "non-18.6 versions may be recorded as diagnostic only and cannot substitute"
            )
            write_json_fsync(evidence_dir / "environment.json", env_record, secrets)
            raise PrerequisiteError(env_record["reference_version_diagnostic"])

        write_json_fsync(evidence_dir / "environment.json", env_record, secrets)

        # Prepare fresh isolated per-run table T outside transactions on both endpoints.
        create_sql = (
            f"CREATE TABLE public.{table_name} ("
            "id integer PRIMARY KEY, "
            "note varchar(30) DEFAULT 'ready', "
            f"CONSTRAINT {uniq_name} UNIQUE (note, id)"
            ")"
        )
        add_sql = f"ALTER TABLE public.{table_name} ADD COLUMN extra integer"
        rename_sql = f"ALTER TABLE public.{table_name} RENAME COLUMN note TO label"

        ref_ddl = ref_session.get_connection("ddl")
        aster_ddl = aster_session.get_connection("ddl")
        ref_session.exec_simple(ref_ddl, "ddl", "prepare_drop_if_exists", f"DROP TABLE IF EXISTS public.{table_name}")
        aster_session.exec_simple(aster_ddl, "ddl", "prepare_drop_if_exists", f"DROP TABLE IF EXISTS public.{table_name}")
        ref_session.exec_simple(ref_ddl, "ddl", "prepare_create_table", create_sql)
        aster_session.exec_simple(aster_ddl, "ddl", "prepare_create_table", create_sql)

        def capture_step(step: str) -> None:
            nonlocal assertions
            ref_l1 = collect_layer1_metadata(ref_session, table_name, step)
            aster_l1 = collect_layer1_metadata(aster_session, table_name, step)
            l1_ok, l1_cnt, l1_diffs = validate_layer1_step(step, uniq_name, aster_l1, ref_l1)
            assertions += l1_cnt
            layer1_diffs.extend(l1_diffs)
            layer1_steps[step] = {
                "passed": l1_ok,
                "diffs": l1_diffs,
                "reference": ref_l1,
                "aster": aster_l1,
            }

            ref_l2 = collect_layer2_catalog(ref_session, table_name, step, binary_transfer)
            aster_l2 = collect_layer2_catalog(aster_session, table_name, step, binary_transfer)
            if step == "initial":
                initial_reloids["reference"] = ref_l2.get("reloid")
                initial_reloids["aster"] = aster_l2.get("reloid")
            l2_ok, l2_cnt, l2_diffs = validate_layer2_step(
                step, uniq_name, aster_l2, ref_l2, initial_reloids
            )
            assertions += l2_cnt
            layer2_diffs.extend(l2_diffs)
            layer2_steps[step] = {
                "passed": l2_ok,
                "diffs": l2_diffs,
                "reference": ref_l2,
                "aster": aster_l2,
            }
            oid_mapping["reference"][step] = {
                "namespace_oid": ref_l2.get("namespace_oid"),
                "reloid": ref_l2.get("reloid"),
                "table_xmin": ref_l2.get("table_xmin"),
                "attnum_to_name": ref_l2.get("attnum_to_name"),
                "indexes": [
                    {
                        "name": idx["name"],
                        "index_oid": idx["index_oid"],
                        "key_attnums": idx["key_attnums"],
                        "key_columns": idx["key_columns"],
                    }
                    for idx in ref_l2.get("indexes", [])
                ],
                "constraints": [
                    {
                        "name": c["name"],
                        "kind": c["kind"],
                        "con_oid": c["con_oid"],
                        "index_oid": c["index_oid"],
                        "conkey_attnums": c["conkey_attnums"],
                        "columns": c["columns"],
                    }
                    for c in ref_l2.get("constraints", [])
                ],
            }
            oid_mapping["aster"][step] = {
                "namespace_oid": aster_l2.get("namespace_oid"),
                "reloid": aster_l2.get("reloid"),
                "table_xmin": aster_l2.get("table_xmin"),
                "attnum_to_name": aster_l2.get("attnum_to_name"),
                "indexes": [
                    {
                        "name": idx["name"],
                        "index_oid": idx["index_oid"],
                        "key_attnums": idx["key_attnums"],
                        "key_columns": idx["key_columns"],
                    }
                    for idx in aster_l2.get("indexes", [])
                ],
                "constraints": [
                    {
                        "name": c["name"],
                        "kind": c["kind"],
                        "con_oid": c["con_oid"],
                        "index_oid": c["index_oid"],
                        "conkey_attnums": c["conkey_attnums"],
                        "columns": c["columns"],
                    }
                    for c in aster_l2.get("constraints", [])
                ],
            }

        required_steps = list(CASE_REQUIRED_STEPS[case_slug])
        completed_steps: list[str] = []

        # Step 1: initial
        capture_step("initial")
        completed_steps.append("initial")

        # Coordinate intermediate DDL transitions with live DataGrip UI operator/tool.
        remaining_waits = len(required_steps)

        def maybe_wait_before_next_ddl(step: str, next_ddl_sql: str) -> None:
            nonlocal remaining_waits
            if not step_handshake:
                return
            ack_path = evidence_dir / f"datagrip_step_{step}_done.json"
            write_ui_session_descriptor(
                session_descriptor_path,
                case_id=case_id,
                case_slug=case_slug,
                run_id=run_id,
                backend=backend,
                table_name=table_name,
                uniq_name=uniq_name,
                aster_public=aster_public,
                ref_public=ref_public,
                marker_path=marker_path,
                current_step=step,
                completed_steps=completed_steps,
                next_ddl=next_ddl_sql,
                step_ack_path=ack_path,
                datagrip_settings=datagrip_settings,
                secrets=secrets,
            )
            now = time.monotonic()
            slice_secs = max(0.25, (overall_ui_deadline - now) / max(1, remaining_waits))
            step_deadline = min(overall_ui_deadline, now + slice_secs)
            found = wait_for_file([ack_path, marker_path], step_deadline)
            remaining_waits = max(1, remaining_waits - 1)
            if found is None:
                step_timeouts.append(step)

        # Step 2: ADD COLUMN extra integer via independent DDL connection
        maybe_wait_before_next_ddl("initial", add_sql)
        ref_session.exec_simple(ref_ddl, "ddl", "ddl_add_column", add_sql)
        aster_session.exec_simple(aster_ddl, "ddl", "ddl_add_column", add_sql)
        capture_step("post_add")
        completed_steps.append("post_add")

        # Step 3 (rename_column & index_identity): RENAME COLUMN note TO label via independent DDL connection
        if "post_rename" in required_steps:
            maybe_wait_before_next_ddl("post_add", rename_sql)
            ref_session.exec_simple(ref_ddl, "ddl", "ddl_rename_column", rename_sql)
            aster_session.exec_simple(aster_ddl, "ddl", "ddl_rename_column", rename_sql)
            capture_step("post_rename")
            completed_steps.append("post_rename")

        # Final handshake descriptor and wait for completion marker.
        write_ui_session_descriptor(
            session_descriptor_path,
            case_id=case_id,
            case_slug=case_slug,
            run_id=run_id,
            backend=backend,
            table_name=table_name,
            uniq_name=uniq_name,
            aster_public=aster_public,
            ref_public=ref_public,
            marker_path=marker_path,
            current_step=completed_steps[-1],
            completed_steps=completed_steps,
            next_ddl=None,
            step_ack_path=None,
            datagrip_settings=datagrip_settings,
            secrets=secrets,
        )
        found_marker = wait_for_file([marker_path], overall_ui_deadline)
        if found_marker is None:
            step_timeouts.append("final_marker")

        layer3_report, l3_cnt = evaluate_layer3_ui_evidence(
            case_slug=case_slug,
            case_id=case_id,
            run_id=run_id,
            table_name=table_name,
            uniq_name=uniq_name,
            marker_path=marker_path,
            evidence_dir=evidence_dir,
            step_timeouts=step_timeouts,
        )
        assertions += l3_cnt

        layer1_passed = all(s["passed"] for s in layer1_steps.values()) and len(layer1_steps) == len(required_steps)
        layer2_passed = all(s["passed"] for s in layer2_steps.values()) and len(layer2_steps) == len(required_steps)

        if not layer1_passed:
            fault_layer = "metadata_layer"
            first_mismatch = layer1_diffs[0] if layer1_diffs else "layer 1 metadata verification failed"
            primary_error = f"[metadata_layer] {first_mismatch}"
        elif not layer2_passed:
            fault_layer = "catalog_layer"
            first_mismatch = layer2_diffs[0] if layer2_diffs else "layer 2 DataGrip catalog introspection failed"
            primary_error = f"[catalog_layer] {first_mismatch}"
        elif not layer3_report.get("marker_valid"):
            fault_layer = "ui_evidence_missing_blocked"
            reasons = layer3_report.get("missing_or_invalid_reasons") or ["missing real DataGrip UI evidence"]
            first_mismatch = reasons[0]
            if "final_marker" in step_timeouts and not layer3_report.get("marker_present"):
                had_timeout = True
            primary_error = f"[ui_evidence_missing_blocked] {first_mismatch}"
        elif not layer3_report.get("matches_catalog"):
            fault_layer = "ui_cache_or_registration_layer"
            mismatches = layer3_report.get("ui_mismatches") or ["UI state disagreed with catalog"]
            first_mismatch = mismatches[0]
            primary_error = f"[ui_cache_or_registration_layer] {first_mismatch}"
        else:
            fault_layer = "none"
            ui_evidence_verified = True
            passed = True
            first_mismatch = None

        correlation_doc = {
            "generated_at": utc_now_iso(),
            "case_id": case_id,
            "case_slug": case_slug,
            "run_id": run_id,
            "backend": backend,
            "required_steps": required_steps,
            "oid_mapping": oid_mapping,
            "layer1_metadata": {
                "passed": layer1_passed,
                "diffs": layer1_diffs,
                "steps": layer1_steps,
            },
            "layer2_catalog": {
                "passed": layer2_passed,
                "diffs": layer2_diffs,
                "steps": layer2_steps,
            },
            "layer3_ui": layer3_report,
            "fault_attribution": {
                "fault_layer": fault_layer,
                "first_mismatch": first_mismatch,
                "ui_evidence_verified": ui_evidence_verified,
            },
        }
        write_json_fsync(evidence_dir / "ui-correlation.json", correlation_doc, secrets)

    except PrerequisiteError as err:
        fault_layer = "environment_or_prerequisite_error"
        had_exception = True
        primary_error = sanitize_value(str(err), secrets)
    except SignalInterrupt as sig:
        fault_layer = "environment_or_prerequisite_error"
        had_exception = True
        primary_error = f"interrupted by signal {sig.signum}"
    except Exception as err:
        had_exception = True
        primary_error = sanitize_value(f"{type(err).__name__}: {err}", secrets)
    finally:
        # Always rollback active transactions, close active connections, drop ONLY this
        # run's table via independent admin connections on both endpoints, and verify disappearance.
        if ref_session is not None:
            cleanup_report["rollback_errors"].extend(ref_session.rollback_live_transactions())
            cleanup_report["connections_closed"]["reference"] = ref_session.close_all()
            ref_cleanup = ref_session.admin_drop_and_verify(table_name)
            cleanup_report["reference"] = ref_cleanup
            cleanup_errors.extend(ref_cleanup.get("errors", []))
        if aster_session is not None:
            cleanup_report["rollback_errors"].extend(aster_session.rollback_live_transactions())
            cleanup_report["connections_closed"]["aster"] = aster_session.close_all()
            aster_cleanup = aster_session.admin_drop_and_verify(table_name)
            cleanup_report["aster"] = aster_cleanup
            cleanup_errors.extend(aster_cleanup.get("errors", []))

        cleanup_errors.extend(cleanup_report["rollback_errors"])
        cleanup_ok = (
            len(cleanup_errors) == 0
            and (ref_session is None or bool((cleanup_report["reference"] or {}).get("verified_gone")))
            and (aster_session is None or bool((cleanup_report["aster"] or {}).get("verified_gone")))
        )
        cleanup_report["cleanup_ok"] = cleanup_ok
        cleanup_report["cleanup_errors"] = cleanup_errors

        if not (evidence_dir / "environment.json").is_file():
            write_json_fsync(evidence_dir / "environment.json", env_record, secrets)
        if not (evidence_dir / "ui-correlation.json").is_file():
            write_json_fsync(
                evidence_dir / "ui-correlation.json",
                {
                    "generated_at": utc_now_iso(),
                    "case_id": case_id,
                    "case_slug": case_slug,
                    "run_id": run_id,
                    "backend": backend,
                    "required_steps": list(CASE_REQUIRED_STEPS[case_slug]),
                    "oid_mapping": oid_mapping,
                    "layer1_metadata": {"passed": False, "diffs": layer1_diffs, "steps": layer1_steps},
                    "layer2_catalog": {"passed": False, "diffs": layer2_diffs, "steps": layer2_steps},
                    "layer3_ui": layer3_report or {"marker_present": False, "marker_valid": False},
                    "fault_attribution": {
                        "fault_layer": fault_layer,
                        "first_mismatch": primary_error,
                        "ui_evidence_verified": False,
                    },
                },
                secrets,
            )

        cleanup_sha = write_json_fsync(evidence_dir / "cleanup.json", cleanup_report, secrets)

        # Never treat missing UI evidence or failed cleanup as passed.
        final_passed = bool(passed and ui_evidence_verified and cleanup_ok and primary_error is None)
        evidence_hashes: dict[str, str | None] = {
            "environment.json": sha256_file(evidence_dir / "environment.json"),
            "aster.jsonl": sha256_file(evidence_dir / "aster.jsonl"),
            "reference.jsonl": sha256_file(evidence_dir / "reference.jsonl"),
            "datagrip_ui_session.json": sha256_file(session_descriptor_path),
            "ui-correlation.json": sha256_file(evidence_dir / "ui-correlation.json"),
            "cleanup.json": cleanup_sha,
        }
        summary = {
            "case_id": case_id,
            "case_slug": case_slug,
            "client_family": "datagrip",
            "backend": backend,
            "run_id": run_id,
            "passed": final_passed,
            "cleanup_ok": cleanup_ok,
            "ui_evidence_verified": ui_evidence_verified,
            "fault_layer": fault_layer,
            "discovered": 1,
            "executed": 1,
            "effective": 1 if final_passed else 0,
            "failed": 0 if final_passed else (0 if had_exception or had_timeout else 1),
            "exceptions": 1 if had_exception else 0,
            "timeouts": 1 if had_timeout else 0,
            "skipped": 0,
            "assertions": assertions,
            "primary_error": primary_error,
            "cleanup_error": "; ".join(cleanup_errors) if cleanup_errors else None,
            "evidence_files": evidence_hashes,
        }
        write_json_fsync(evidence_dir / "summary.json", summary, secrets)

    if primary_error:
        sys.stderr.write(f"{case_id} failed: {sanitize_value(primary_error, secrets)}\n")
    if cleanup_errors:
        sys.stderr.write(
            f"{case_id} cleanup_error: {sanitize_value('; '.join(cleanup_errors), secrets)}\n"
        )
    if passed and ui_evidence_verified and cleanup_ok and primary_error is None:
        return 0
    return 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="PG19 real DataGrip workflow harness")
    parser.add_argument(
        "--case",
        required=True,
        choices=VALID_CASES,
        help="DataGrip refresh workflow case slug to execute",
    )
    args = parser.parse_args(argv)
    return run_case(args.case)


if __name__ == "__main__":
    raise SystemExit(main())
