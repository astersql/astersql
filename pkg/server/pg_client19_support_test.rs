// Copyright 2026 AsterSQL.
//! Shared PG19 real-client end-to-end test harness for libpq, psql, JDBC, DataGrip, and GORM.
//!
//! Enforces the common PG19_CONFIG / PG19_BACKEND contract without mocking clients, SQL,
//! metadata, or transactions:
//! - `PG19_BACKEND=local`: starts a real AsterSQL server (`start_client_server` with
//!   `CreateAnalyzeSession` and `InsecureRootOnly`), creates a unique per-run database and
//!   MySQL health probe table, runs the real external client, and verifies full cleanup.
//! - `PG19_BACKEND=tikv`: connects strictly to the configured isolated RealTiKV service
//!   without ever falling back to `local`.
//! - Both modes require a real PostgreSQL 18.6 reference DSN (`reference_dsn`) and never
//!   silently skip missing prerequisites or leak raw credentials/DSN strings.

use crate::pg_client_integration_test::{
    CloseServer, mysql_handshake, mysql_packet, mysql_query, mysql_read, start_client_server,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pg19Backend {
    Local,
    Tikv,
}

impl Pg19Backend {
    pub(super) fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim) {
            Some("local") => Ok(Self::Local),
            Some("tikv") => Ok(Self::Tikv),
            Some(other) if !other.is_empty() => Err(format!(
                "invalid PG19_BACKEND={other:?}; expected 'local' or 'tikv' (no implicit fallback)"
            )),
            _ => Err(
                "PG19_BACKEND must be explicitly set to 'local' or 'tikv' (no implicit fallback)"
                    .into(),
            ),
        }
    }

    pub(super) fn from_env() -> Result<Self, String> {
        let raw = std::env::var("PG19_BACKEND").ok();
        Self::parse(raw.as_deref())
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Tikv => "tikv",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Pg19Config {
    pub(super) reference_dsn: String,
    pub(super) aster_dsn: Option<String>,
    pub(super) mysql_host: Option<String>,
    pub(super) mysql_port: Option<u16>,
    pub(super) mysql_database: Option<String>,
    pub(super) client_path: Option<String>,
    pub(super) driver_path: Option<String>,
    pub(super) runtime_path: Option<String>,
    pub(super) evidence_dir: PathBuf,
    pub(super) run_id: String,
    pub(super) timeout_seconds: u64,
    pub(super) cleanup_timeout_seconds: u64,
    pub(super) extra: BTreeMap<String, Value>,
}

impl Pg19Config {
    pub(super) fn load_from_env(backend: Pg19Backend) -> Result<Self, String> {
        let raw_path = std::env::var("PG19_CONFIG").map_err(|_| {
            "PG19_CONFIG must point to a private absolute-path JSON configuration file".to_string()
        })?;
        let path = PathBuf::from(&raw_path);
        if !path.is_absolute() {
            return Err("PG19_CONFIG must be an absolute path".into());
        }
        let bytes = std::fs::read(&path)
            .map_err(|err| format!("failed to read PG19_CONFIG file: {err}"))?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|err| format!("failed to parse PG19_CONFIG JSON: {err}"))?;
        Self::from_json(&value, backend)
    }

    pub(super) fn from_json(value: &Value, backend: Pg19Backend) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "PG19_CONFIG root must be a JSON object".to_string())?;

        let reference_dsn = required_nonempty_string(obj, "reference_dsn")?;
        let aster_dsn = optional_nonempty_string(obj, "aster_dsn")?;
        let mysql_host = optional_nonempty_string(obj, "mysql_host")?;
        let mysql_port = optional_u16(obj, "mysql_port")?;
        let mysql_database = optional_nonempty_string(obj, "mysql_database")?;
        let client_path = optional_nonempty_string(obj, "client_path")?;
        let driver_path = optional_nonempty_string(obj, "driver_path")?;
        let runtime_path = optional_nonempty_string(obj, "runtime_path")?;

        let evidence_raw = required_nonempty_string(obj, "evidence_dir")?;
        let evidence_dir = PathBuf::from(&evidence_raw);
        if !evidence_dir.is_absolute() {
            return Err("PG19_CONFIG field 'evidence_dir' must be an absolute path".into());
        }

        let run_id = required_nonempty_string(obj, "run_id")?;
        if !is_safe_run_id(&run_id) {
            return Err(format!(
                "PG19_CONFIG field 'run_id' contains unsafe characters: {run_id:?}"
            ));
        }

        let timeout_seconds = required_positive_u64(obj, "timeout_seconds")?;
        let cleanup_timeout_seconds = required_positive_u64(obj, "cleanup_timeout_seconds")?;

        if backend == Pg19Backend::Tikv {
            if aster_dsn.is_none() {
                return Err(
                    "PG19_BACKEND=tikv requires non-empty 'aster_dsn' in PG19_CONFIG (no fallback to local)"
                        .into(),
                );
            }
            if mysql_host.is_none() || mysql_port.is_none() {
                return Err(
                    "PG19_BACKEND=tikv requires 'mysql_host' and 'mysql_port' for same-server MySQL health checks"
                        .into(),
                );
            }
        }

        let known = [
            "reference_dsn",
            "aster_dsn",
            "mysql_host",
            "mysql_port",
            "mysql_database",
            "client_path",
            "driver_path",
            "runtime_path",
            "evidence_dir",
            "run_id",
            "timeout_seconds",
            "cleanup_timeout_seconds",
        ];
        let mut extra = BTreeMap::new();
        for (k, v) in obj {
            if !known.contains(&k.as_str()) {
                extra.insert(k.clone(), v.clone());
            }
        }

        Ok(Self {
            reference_dsn,
            aster_dsn,
            mysql_host,
            mysql_port,
            mysql_database,
            client_path,
            driver_path,
            runtime_path,
            evidence_dir,
            run_id,
            timeout_seconds,
            cleanup_timeout_seconds,
            extra,
        })
    }

    pub(super) fn redacted_summary(&self, backend: Pg19Backend, case_id: &str) -> Value {
        json!({
            "backend": backend.as_str(),
            "case_id": case_id,
            "run_id": self.run_id,
            "evidence_dir": self.evidence_dir.to_string_lossy(),
            "reference_dsn": redact_dsn(&self.reference_dsn),
            "aster_dsn": self.aster_dsn.as_deref().map(redact_dsn),
            "mysql_host": self.mysql_host,
            "mysql_port": self.mysql_port,
            "mysql_database": self.mysql_database,
            "client_path": self.client_path,
            "driver_path": self.driver_path,
            "runtime_path": self.runtime_path,
            "timeout_seconds": self.timeout_seconds,
            "cleanup_timeout_seconds": self.cleanup_timeout_seconds,
        })
    }
}

pub(super) fn is_safe_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= 64
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(super) fn sanitize_sql_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, 'r');
    }
    out
}

pub(super) fn redact_dsn(dsn: &str) -> String {
    let trimmed = dsn.trim();
    if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
        if let Some(scheme_end) = trimmed.find("://") {
            let scheme = &trimmed[..scheme_end + 3];
            let rest = &trimmed[scheme_end + 3..];
            if let Some(at_pos) = rest.find('@') {
                return format!("{scheme}<redacted>@{}", &rest[at_pos + 1..]);
            }
        }
    }
    let mut parts = Vec::new();
    for token in trimmed.split_whitespace() {
        if let Some((key, _)) = token.split_once('=') {
            let lower = key.to_ascii_lowercase();
            if lower.contains("pass") || lower.contains("secret") || lower.contains("token") {
                parts.push(format!("{key}=<redacted>"));
                continue;
            }
        }
        parts.push(token.to_string());
    }
    parts.join(" ")
}

fn required_nonempty_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, String> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.trim().to_string()),
        _ => Err(format!(
            "PG19_CONFIG requires non-empty string field '{key}'"
        )),
    }
}

fn optional_nonempty_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        _ => Err(format!(
            "PG19_CONFIG field '{key}' must be a string or null"
        )),
    }
}

fn optional_u16(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u16>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .filter(|&v| v > 0)
            .map(Some)
            .ok_or_else(|| format!("PG19_CONFIG field '{key}' must be a valid TCP port (1-65535)")),
        _ => Err(format!(
            "PG19_CONFIG field '{key}' must be an integer port or null"
        )),
    }
}

fn required_positive_u64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<u64, String> {
    match obj.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|&v| v > 0)
            .ok_or_else(|| format!("PG19_CONFIG field '{key}' must be a positive integer")),
        _ => Err(format!(
            "PG19_CONFIG requires positive integer field '{key}'"
        )),
    }
}

#[derive(Debug, Clone)]
pub(super) struct PreparedRuntimeConfig {
    pub(super) path: PathBuf,
    pub(super) case_evidence_dir: PathBuf,
    pub(super) mysql_host: String,
    pub(super) mysql_port: u16,
    pub(super) mysql_probe_sql: String,
    pub(super) mysql_expected_value: Vec<u8>,
}

struct LocalServerState {
    domain: Arc<astersql_domain::Domain>,
    native: astersql_session::runtime::ConcreteSession,
    server: Arc<crate::server::Server>,
    database: String,
    pg_addr: SocketAddr,
    mysql_addr: SocketAddr,
}

pub(super) struct Pg19Harness {
    pub(super) backend: Pg19Backend,
    pub(super) config: Pg19Config,
    pub(super) client_family: &'static str,
    pub(super) case_id: String,
    pub(super) runtime: PreparedRuntimeConfig,
    _temp_dir: tempfile::TempDir,
    local_server: Option<LocalServerState>,
    mysql_probes: Vec<Value>,
}

impl Pg19Harness {
    pub(super) fn start(client_family: &'static str, case_slug: &str) -> Self {
        let backend = Pg19Backend::from_env().unwrap_or_else(|e| panic!("{e}"));
        let config = Pg19Config::load_from_env(backend).unwrap_or_else(|e| panic!("{e}"));
        let case_id = format!("pg19_{client_family}_{case_slug}");
        let case_evidence_dir = config
            .evidence_dir
            .join(&config.run_id)
            .join(&case_id);
        std::fs::create_dir_all(&case_evidence_dir)
            .expect("create PG19 case evidence directory");

        let temp_dir = tempfile::Builder::new()
            .prefix(&format!("pg19_{client_family}_{case_slug}_"))
            .tempdir()
            .expect("create private PG19 runtime config tempdir");
        let runtime_config_path = temp_dir.path().join("pg19_runtime_config.json");

        let (
            local_server,
            resolved_aster_dsn,
            mysql_host,
            mysql_port,
            mysql_database,
            mysql_probe_sql,
            mysql_expected_value,
            storage_label,
            auth_label,
        ) = match backend {
            Pg19Backend::Local => {
                let (domain, native) = astersql_session::runtime::CreateAnalyzeSession()
                    .expect("initialize local CreateAnalyzeSession test storage");
                let server = start_client_server(domain.clone(), Some(0));
                let pg_addr = server
                    .postgres_listener_addr()
                    .expect("local server postgres listener address");
                let mysql_addr = server
                    .listener_addr()
                    .expect("local server mysql listener address");
                let database = format!(
                    "pg19_{}_{}_{}",
                    sanitize_sql_ident(client_family),
                    sanitize_sql_ident(case_slug),
                    sanitize_sql_ident(&config.run_id)
                );
                native
                    .execute(&format!("CREATE DATABASE `{database}`"))
                    .expect("create isolated per-run local database");
                native
                    .execute(&format!(
                        "CREATE TABLE `{database}`.`pg19_mysql_health` (id INT PRIMARY KEY, marker VARCHAR(32))"
                    ))
                    .expect("create local MySQL health probe table");
                native
                    .execute(&format!(
                        "INSERT INTO `{database}`.`pg19_mysql_health` VALUES (19, 'pg19_ok')"
                    ))
                    .expect("seed local MySQL health probe row");

                let aster_dsn = format!(
                    "host=127.0.0.1 port={} dbname={database} user=root sslmode=disable gssencmode=disable",
                    pg_addr.port()
                );
                let probe_sql = format!(
                    "SELECT marker FROM `{database}`.`pg19_mysql_health` WHERE id = 19"
                );
                let state = LocalServerState {
                    domain,
                    native,
                    server,
                    database: database.clone(),
                    pg_addr,
                    mysql_addr,
                };
                (
                    Some(state),
                    aster_dsn,
                    "127.0.0.1".to_string(),
                    mysql_addr.port(),
                    database,
                    probe_sql,
                    b"pg19_ok".to_vec(),
                    "CreateAnalyzeSession test storage",
                    "InsecureRootOnly",
                )
            }
            Pg19Backend::Tikv => {
                let aster_dsn = config
                    .aster_dsn
                    .clone()
                    .expect("tikv backend validated aster_dsn");
                let host = config
                    .mysql_host
                    .clone()
                    .expect("tikv backend validated mysql_host");
                let port = config
                    .mysql_port
                    .expect("tikv backend validated mysql_port");
                let db = config
                    .mysql_database
                    .clone()
                    .unwrap_or_else(|| "test".to_string());
                (
                    None,
                    aster_dsn,
                    host,
                    port,
                    db,
                    "SELECT 19 AS pg19_health".to_string(),
                    b"19".to_vec(),
                    "RealTiKV",
                    "configured_tikv_service",
                )
            }
        };

        let mut runtime_json = json!({
            "backend": backend.as_str(),
            "client_family": client_family,
            "case_slug": case_slug,
            "case_id": case_id,
            "reference_dsn": config.reference_dsn,
            "aster_dsn": resolved_aster_dsn,
            "mysql_host": mysql_host,
            "mysql_port": mysql_port,
            "mysql_database": mysql_database,
            "client_path": config.client_path,
            "driver_path": config.driver_path,
            "runtime_path": config.runtime_path,
            "evidence_dir": case_evidence_dir.to_string_lossy(),
            "run_id": config.run_id,
            "timeout_seconds": config.timeout_seconds,
            "cleanup_timeout_seconds": config.cleanup_timeout_seconds,
            "storage": storage_label,
            "authentication": auth_label,
        });
        if let Some(map) = runtime_json.as_object_mut() {
            for (k, v) in &config.extra {
                map.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }

        write_private_json(&runtime_config_path, &runtime_json)
            .expect("write private runtime PG19_CONFIG");

        let frozen_path = case_evidence_dir.join("harness-config-redacted.json");
        let _ = std::fs::write(
            &frozen_path,
            serde_json::to_vec_pretty(&config.redacted_summary(backend, &case_id)).unwrap(),
        );

        Self {
            backend,
            config,
            client_family,
            case_id,
            runtime: PreparedRuntimeConfig {
                path: runtime_config_path,
                case_evidence_dir,
                mysql_host,
                mysql_port,
                mysql_probe_sql,
                mysql_expected_value,
            },
            _temp_dir: temp_dir,
            local_server,
            mysql_probes: Vec::new(),
        }
    }

    pub(super) fn run_command_and_verify(mut self, mut cmd: Command) {
        cmd.env("PG19_CONFIG", &self.runtime.path)
            .env("PG19_BACKEND", self.backend.as_str())
            .env("PG19_CASE", &self.case_id)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut primary_error: Option<String> = None;
        let mut child_exit_record = json!({
            "spawned": false,
            "timed_out": false,
            "code": Value::Null,
            "success": false,
        });

        let mut mysql_conn = match open_mysql_probe_conn(
            &self.runtime.mysql_host,
            self.runtime.mysql_port,
            Duration::from_secs(self.config.cleanup_timeout_seconds.min(10).max(2)),
        ) {
            Ok(conn) => Some(conn),
            Err(err) => {
                primary_error = Some(format!("same-server MySQL before-probe connect failed: {err}"));
                None
            }
        };

        if let Some(ref mut socket) = mysql_conn {
            match run_mysql_probe_step(
                socket,
                "before",
                &self.runtime.mysql_probe_sql,
                &self.runtime.mysql_expected_value,
            ) {
                Ok(obs) => self.mysql_probes.push(obs),
                Err(err) => {
                    primary_error = Some(format!("same-server MySQL before-probe failed: {err}"));
                }
            }
        }

        if primary_error.is_none() {
            match cmd.spawn() {
                Err(err) => {
                    primary_error = Some(format!("failed to spawn client harness: {err}"));
                }
                Ok(mut child) => {
                    let stdout_handle = child.stdout.take().map(spawn_pipe_reader);
                    let stderr_handle = child.stderr.take().map(spawn_pipe_reader);
                    let deadline =
                        Instant::now() + Duration::from_secs(self.config.timeout_seconds);
                    let mut during_probed = false;
                    let mut timed_out = false;
                    let mut exit_status = None;

                    loop {
                        if !during_probed {
                            if let Some(ref mut socket) = mysql_conn {
                                match run_mysql_probe_step(
                                    socket,
                                    "during",
                                    &self.runtime.mysql_probe_sql,
                                    &self.runtime.mysql_expected_value,
                                ) {
                                    Ok(obs) => self.mysql_probes.push(obs),
                                    Err(err) => {
                                        if primary_error.is_none() {
                                            primary_error = Some(format!(
                                                "same-server MySQL during-probe failed: {err}"
                                            ));
                                        }
                                    }
                                }
                                during_probed = true;
                            }
                        }

                        match child.try_wait() {
                            Ok(Some(status)) => {
                                exit_status = Some(status);
                                break;
                            }
                            Ok(None) => {
                                if Instant::now() >= deadline {
                                    timed_out = true;
                                    let _ = child.kill();
                                    exit_status = child.wait().ok();
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            Err(err) => {
                                primary_error.get_or_insert_with(|| {
                                    format!("failed waiting on client process: {err}")
                                });
                                let _ = child.kill();
                                exit_status = child.wait().ok();
                                break;
                            }
                        }
                    }

                    let stdout_text = stdout_handle
                        .and_then(|h| h.join().ok())
                        .unwrap_or_default();
                    let stderr_text = stderr_handle
                        .and_then(|h| h.join().ok())
                        .unwrap_or_default();

                    let code = exit_status.and_then(|s| s.code());
                    let success = !timed_out && exit_status.is_some_and(|s| s.success());
                    child_exit_record = json!({
                        "spawned": true,
                        "timed_out": timed_out,
                        "code": code,
                        "success": success,
                        "stdout_bytes": stdout_text.len(),
                        "stderr_bytes": stderr_text.len(),
                    });

                    if timed_out {
                        primary_error.get_or_insert_with(|| {
                            format!(
                                "{} timed out after {}s\nstdout:\n{}\nstderr:\n{}",
                                self.case_id,
                                self.config.timeout_seconds,
                                stdout_text.trim(),
                                stderr_text.trim()
                            )
                        });
                    } else if !success {
                        primary_error.get_or_insert_with(|| {
                            format!(
                                "{} client exited with {:?}\nstdout:\n{}\nstderr:\n{}",
                                self.case_id,
                                code,
                                stdout_text.trim(),
                                stderr_text.trim()
                            )
                        });
                    }
                }
            }
        }

        // After-probe runs even when primary failed, but never overwrites primary_error.
        let mut after_probe_error: Option<String> = None;
        if let Some(ref mut socket) = mysql_conn {
            match run_mysql_probe_step(
                socket,
                "after",
                &self.runtime.mysql_probe_sql,
                &self.runtime.mysql_expected_value,
            ) {
                Ok(obs) => self.mysql_probes.push(obs),
                Err(err) => {
                    after_probe_error = Some(format!("same-server MySQL after-probe failed: {err}"));
                }
            }
            // Send COM_QUIT cleanly.
            mysql_packet(socket, 0, &[0x01]);
            drop(mysql_conn);
        }

        // Finally cleanup: drop local database, close server, verify ports & PG resource counts.
        let cleanup_result = self.cleanup_local_resources();

        let _ = std::fs::write(
            self.runtime.case_evidence_dir.join("mysql-health.json"),
            serde_json::to_vec_pretty(&self.mysql_probes).unwrap(),
        );
        let _ = std::fs::write(
            self.runtime.case_evidence_dir.join("child-exit.json"),
            serde_json::to_vec_pretty(&child_exit_record).unwrap(),
        );
        let _ = std::fs::write(
            self.runtime.case_evidence_dir.join("rust-cleanup.json"),
            serde_json::to_vec_pretty(&cleanup_result.evidence).unwrap(),
        );

        let summary_check = if primary_error.is_none() {
            validate_summary_file(&self.runtime.case_evidence_dir.join("summary.json"), &self.case_id)
        } else {
            Ok(())
        };

        if let Some(err) = primary_error {
            let mut details = vec![format!("primary_error: {err}")];
            if let Some(after_err) = after_probe_error {
                details.push(format!("mysql_after_probe_error: {after_err}"));
            }
            if let Some(cleanup_err) = cleanup_result.error {
                details.push(format!("cleanup_error: {cleanup_err}"));
            }
            panic!("{}", details.join("\n"));
        }
        if let Some(after_err) = after_probe_error {
            panic!("{after_err}");
        }
        if let Some(cleanup_err) = cleanup_result.error {
            panic!("cleanup failed: {cleanup_err}");
        }
        if let Err(summary_err) = summary_check {
            panic!("evidence summary validation failed: {summary_err}");
        }
    }

    fn cleanup_local_resources(&mut self) -> CleanupOutcome {
        let Some(state) = self.local_server.take() else {
            return CleanupOutcome {
                evidence: json!({
                    "backend": "tikv",
                    "local_server_started": false,
                    "cleanup_ok": true,
                }),
                error: None,
            };
        };

        let mut errors = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(self.config.cleanup_timeout_seconds);
        let service = state.server.postgres_service_for_test();
        while service.resource_counts() != (0, 0, 0) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let counts_before_close = service.resource_counts();
        if counts_before_close != (0, 0, 0) {
            errors.push(format!(
                "PG active/socket/worker counts did not drain before server close: {counts_before_close:?}"
            ));
        }

        let _close_guard = CloseServer(&state.server);
        state.server.close();
        let counts_after_close = service.resource_counts();

        let drop_res = state
            .native
            .execute(&format!("DROP DATABASE IF EXISTS `{}`", state.database));
        let database_dropped = drop_res.is_ok();
        if let Err(err) = drop_res {
            errors.push(format!("DROP DATABASE {} failed: {err:?}", state.database));
        }
        drop(state.native);
        state.domain.close();

        let pg_closed = TcpStream::connect_timeout(&state.pg_addr, Duration::from_secs(1)).is_err();
        let mysql_closed =
            TcpStream::connect_timeout(&state.mysql_addr, Duration::from_secs(1)).is_err();
        if !pg_closed {
            errors.push(format!("local PG listener {} still accepted connections", state.pg_addr));
        }
        if !mysql_closed {
            errors.push(format!(
                "local MySQL listener {} still accepted connections",
                state.mysql_addr
            ));
        }

        CleanupOutcome {
            evidence: json!({
                "backend": "local",
                "local_server_started": true,
                "database_dropped": database_dropped,
                "postgres_port_closed": pg_closed,
                "mysql_port_closed": mysql_closed,
                "pg_resource_counts_before_close": [
                    counts_before_close.0,
                    counts_before_close.1,
                    counts_before_close.2,
                ],
                "pg_resource_counts_after_close": [
                    counts_after_close.0,
                    counts_after_close.1,
                    counts_after_close.2,
                ],
                "cleanup_ok": errors.is_empty(),
            }),
            error: if errors.is_empty() {
                None
            } else {
                Some(errors.join("; "))
            },
        }
    }
}

struct CleanupOutcome {
    evidence: Value,
    error: Option<String>,
}

impl Drop for Pg19Harness {
    fn drop(&mut self) {
        if self.local_server.is_some() {
            let _ = self.cleanup_local_resources();
        }
    }
}

fn open_mysql_probe_conn(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let mut socket = TcpStream::connect((host, port))
        .map_err(|err| format!("connect {host}:{port}: {err}"))?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(|err| format!("set_read_timeout: {err}"))?;
    socket
        .set_write_timeout(Some(timeout))
        .map_err(|err| format!("set_write_timeout: {err}"))?;
    mysql_handshake(&mut socket);
    Ok(socket)
}

fn run_mysql_probe_step(
    socket: &mut TcpStream,
    phase: &str,
    sql: &str,
    expected: &[u8],
) -> Result<Value, String> {
    let rows = mysql_query(socket, sql);
    let actual = rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.as_deref());
    let select_ok = actual == Some(expected);

    mysql_packet(socket, 0, &[0x0e]); // COM_PING
    let ping_reply = mysql_read(socket);
    let ping_ok = ping_reply.first() == Some(&0);

    let record = json!({
        "phase": phase,
        "sql": sql,
        "select_ok": select_ok,
        "ping_ok": ping_ok,
        "row_count": rows.len(),
    });
    if !select_ok {
        return Err(format!(
            "MySQL {phase} SELECT returned unexpected rows: {rows:?}"
        ));
    }
    if !ping_ok {
        return Err(format!("MySQL {phase} COM_PING did not return OK packet"));
    }
    Ok(record)
}

fn spawn_pipe_reader<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn write_private_json(path: &Path, value: &Value) -> Result<(), String> {
    let payload = serde_json::to_vec_pretty(value)
        .map_err(|err| format!("serialize runtime config: {err}"))?;
    std::fs::write(path, payload).map_err(|err| format!("write runtime config: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("chmod 0600 runtime config: {err}"))?;
    }
    Ok(())
}

pub(super) fn validate_summary_file(path: &Path, expected_case_id: &str) -> Result<(), String> {
    let raw = std::fs::read(path)
        .map_err(|err| format!("missing client evidence summary at {}: {err}", path.display()))?;
    let summary: Value = serde_json::from_slice(&raw)
        .map_err(|err| format!("invalid summary.json: {err}"))?;
    validate_summary_value(&summary, expected_case_id)
}

pub(super) fn validate_summary_value(summary: &Value, expected_case_id: &str) -> Result<(), String> {
    let obj = summary
        .as_object()
        .ok_or_else(|| "summary.json root must be a JSON object".to_string())?;
    let case_id = obj
        .get("case_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if case_id != expected_case_id {
        return Err(format!(
            "summary case_id mismatch: expected {expected_case_id:?}, got {case_id:?}"
        ));
    }
    let passed = obj.get("passed").and_then(Value::as_bool).unwrap_or(false);
    let cleanup_ok = obj
        .get("cleanup_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let effective = obj
        .get("effective")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let assertions = obj
        .get("assertions")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let failed = obj.get("failed").and_then(Value::as_u64).unwrap_or(1);
    let exceptions = obj.get("exceptions").and_then(Value::as_u64).unwrap_or(1);
    let timeouts = obj.get("timeouts").and_then(Value::as_u64).unwrap_or(1);
    let skipped = obj.get("skipped").and_then(Value::as_u64).unwrap_or(1);

    if !passed {
        return Err("summary reports passed=false".into());
    }
    if !cleanup_ok {
        return Err("summary reports cleanup_ok=false".into());
    }
    if effective == 0 {
        return Err("summary reports effective=0 (zero effective cases cannot pass)".into());
    }
    if assertions == 0 {
        return Err("summary reports assertions=0 (zero assertions cannot pass)".into());
    }
    if failed != 0 || exceptions != 0 || timeouts != 0 || skipped != 0 {
        return Err(format!(
            "summary reports non-zero failures/skips: failed={failed}, exceptions={exceptions}, timeouts={timeouts}, skipped={skipped}"
        ));
    }
    Ok(())
}

#[test]
fn pg19_support_backend_parsing_fails_closed() {
    assert_eq!(Pg19Backend::parse(Some("local")).unwrap(), Pg19Backend::Local);
    assert_eq!(Pg19Backend::parse(Some("tikv")).unwrap(), Pg19Backend::Tikv);
    assert!(Pg19Backend::parse(None).is_err());
    assert!(Pg19Backend::parse(Some("")).is_err());
    assert!(Pg19Backend::parse(Some("mock")).is_err());
}

#[test]
fn pg19_support_config_validation_and_redaction() {
    let local_json = json!({
        "reference_dsn": "postgresql://refuser:supersecret@127.0.0.1:5432/postgres",
        "evidence_dir": "/tmp/pg19-evidence",
        "run_id": "run_20261230_01",
        "timeout_seconds": 60,
        "cleanup_timeout_seconds": 15,
    });
    let cfg = Pg19Config::from_json(&local_json, Pg19Backend::Local).unwrap();
    let summary = cfg.redacted_summary(Pg19Backend::Local, "pg19_libpq_insert_read");
    let rendered = summary.to_string();
    assert!(!rendered.contains("supersecret"));
    assert!(rendered.contains("<redacted>"));

    // tikv mode must reject missing aster_dsn / mysql endpoint without falling back to local.
    assert!(Pg19Config::from_json(&local_json, Pg19Backend::Tikv).is_err());

    let tikv_json = json!({
        "reference_dsn": "host=127.0.0.1 port=5432 user=pg password=topsecret dbname=postgres",
        "aster_dsn": "host=127.0.0.1 port=5433 user=root password=astersecret dbname=test",
        "mysql_host": "127.0.0.1",
        "mysql_port": 4000,
        "evidence_dir": "/tmp/pg19-evidence",
        "run_id": "run_20261230_02",
        "timeout_seconds": 60,
        "cleanup_timeout_seconds": 15,
    });
    let tikv_cfg = Pg19Config::from_json(&tikv_json, Pg19Backend::Tikv).unwrap();
    let tikv_rendered = tikv_cfg
        .redacted_summary(Pg19Backend::Tikv, "pg19_libpq_insert_read")
        .to_string();
    assert!(!tikv_rendered.contains("topsecret"));
    assert!(!tikv_rendered.contains("astersecret"));

    // Relative evidence_dir and unsafe run_id must be rejected.
    let bad_dir = json!({
        "reference_dsn": "postgresql://127.0.0.1/postgres",
        "evidence_dir": "relative/path",
        "run_id": "ok_run",
        "timeout_seconds": 10,
        "cleanup_timeout_seconds": 5,
    });
    assert!(Pg19Config::from_json(&bad_dir, Pg19Backend::Local).is_err());

    let bad_run_id = json!({
        "reference_dsn": "postgresql://127.0.0.1/postgres",
        "evidence_dir": "/tmp/ev",
        "run_id": "bad; DROP TABLE x",
        "timeout_seconds": 10,
        "cleanup_timeout_seconds": 5,
    });
    assert!(Pg19Config::from_json(&bad_run_id, Pg19Backend::Local).is_err());
}

#[test]
fn pg19_support_summary_validation_rejects_zero_or_skipped() {
    let valid = json!({
        "case_id": "pg19_libpq_insert_read",
        "passed": true,
        "cleanup_ok": true,
        "discovered": 1,
        "executed": 1,
        "effective": 1,
        "failed": 0,
        "exceptions": 0,
        "timeouts": 0,
        "skipped": 0,
        "assertions": 12,
    });
    assert!(validate_summary_value(&valid, "pg19_libpq_insert_read").is_ok());

    let mut zero_assertions = valid.clone();
    zero_assertions["assertions"] = json!(0);
    assert!(validate_summary_value(&zero_assertions, "pg19_libpq_insert_read").is_err());

    let mut skipped = valid.clone();
    skipped["skipped"] = json!(1);
    assert!(validate_summary_value(&skipped, "pg19_libpq_insert_read").is_err());

    let mut cleanup_failed = valid.clone();
    cleanup_failed["cleanup_ok"] = json!(false);
    assert!(validate_summary_value(&cleanup_failed, "pg19_libpq_insert_read").is_err());
}
