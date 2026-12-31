// Copyright 2026 AsterSQL.
//! PG19 real pgJDBC 42.7.13 end-to-end workflow tests (Tasks 12–17).
//!
//! Launches `testdata/pg19_jdbc/Pg19Workflow.java` via single-file Java source execution
//! (`java --class-path <single-pgjdbc-jar> Pg19Workflow.java --case <slug>`) through the
//! shared `Pg19Harness` contract against both a real PostgreSQL 18.6 reference instance
//! and AsterSQL (`PG19_BACKEND=local` or `PG19_BACKEND=tikv`).

use crate::pg_client19_support_test::Pg19Harness;
use std::path::{Path, PathBuf};
use std::process::Command;

const JDBC_CASE_SLUGS: [&str; 6] = [
    "insert_null",
    "update_delete",
    "commit",
    "rollback",
    "error_recovery",
    "threshold",
];

fn jdbc_workflow_source_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pg19_jdbc")
        .join("Pg19Workflow.java")
}

fn resolve_java_executable(runtime_path: Option<&str>) -> String {
    match runtime_path.map(str::trim) {
        Some(path) if !path.is_empty() => path.to_string(),
        _ => "java".to_string(),
    }
}

fn validate_driver_jar(driver_path: Option<&str>) -> Result<PathBuf, String> {
    let raw = driver_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "PG19_CONFIG requires non-empty 'driver_path' pointing to a single pgJDBC .jar file"
                .to_string()
        })?;

    // Reject classpath lists, globs, or multiple jar entries explicitly.
    if raw.contains(';') || raw.contains(',') || raw.contains('*') || raw.contains('?') {
        return Err(format!(
            "driver_path must reference exactly one .jar file without separators or wildcards: {raw:?}"
        ));
    }
    // Reject Unix classpath separator ':' (allowing only a Windows drive letter prefix like C:\).
    let colon_disallowed = raw
        .match_indices(':')
        .any(|(idx, _)| !(idx == 1 && raw.as_bytes()[0].is_ascii_alphabetic()));
    if colon_disallowed {
        return Err(format!(
            "driver_path must reference exactly one .jar file, not a classpath list: {raw:?}"
        ));
    }

    let path = PathBuf::from(raw);
    let metadata = std::fs::metadata(&path).map_err(|err| {
        format!(
            "driver_path '{}' is not accessible: {err}",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "driver_path '{}' must be a single regular .jar file, not a directory",
            path.display()
        ));
    }
    let is_jar = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"));
    if !is_jar {
        return Err(format!(
            "driver_path '{}' must have a .jar extension",
            path.display()
        ));
    }
    Ok(path)
}

fn build_jdbc_command(
    java_bin: &str,
    driver_jar: &Path,
    workflow_source: &Path,
    case_slug: &str,
) -> Result<Command, String> {
    if !JDBC_CASE_SLUGS.contains(&case_slug) {
        return Err(format!("unsupported PG19 JDBC case slug: {case_slug:?}"));
    }
    if !workflow_source.is_file() {
        return Err(format!(
            "Pg19Workflow.java not found at '{}'",
            workflow_source.display()
        ));
    }
    let mut cmd = Command::new(java_bin);
    cmd.arg("--class-path")
        .arg(driver_jar)
        .arg(workflow_source)
        .arg("--case")
        .arg(case_slug);
    Ok(cmd)
}

fn run_jdbc_case(case_slug: &str) {
    let harness = Pg19Harness::start("jdbc", case_slug);
    let java_bin = resolve_java_executable(harness.config.runtime_path.as_deref());
    let driver_jar = validate_driver_jar(harness.config.driver_path.as_deref())
        .unwrap_or_else(|err| panic!("pg19_jdbc_{case_slug} prerequisite failed: {err}"));
    let workflow_source = jdbc_workflow_source_path();
    let cmd = build_jdbc_command(&java_bin, &driver_jar, &workflow_source, case_slug)
        .unwrap_or_else(|err| panic!("pg19_jdbc_{case_slug} command setup failed: {err}"));
    harness.run_command_and_verify(cmd);
}

#[test]
fn pg19_jdbc_insert_null() {
    run_jdbc_case("insert_null");
}

#[test]
fn pg19_jdbc_update_delete() {
    run_jdbc_case("update_delete");
}

#[test]
fn pg19_jdbc_commit() {
    run_jdbc_case("commit");
}

#[test]
fn pg19_jdbc_rollback() {
    run_jdbc_case("rollback");
}

#[test]
fn pg19_jdbc_error_recovery() {
    run_jdbc_case("error_recovery");
}

#[test]
fn pg19_jdbc_threshold() {
    run_jdbc_case("threshold");
}

#[test]
fn pg19_jdbc_case_slugs_and_workflow_source_exist() {
    assert_eq!(JDBC_CASE_SLUGS.len(), 6);
    assert_eq!(
        JDBC_CASE_SLUGS,
        [
            "insert_null",
            "update_delete",
            "commit",
            "rollback",
            "error_recovery",
            "threshold",
        ]
    );
    let workflow_path = jdbc_workflow_source_path();
    assert!(
        workflow_path.is_file(),
        "expected Pg19Workflow.java at {}",
        workflow_path.display()
    );
}

#[test]
fn pg19_jdbc_driver_jar_validation_fails_closed() {
    let dir = tempfile::tempdir().expect("create tempdir for jar validation test");
    let jar_a = dir.path().join("postgresql-42.7.13.jar");
    let jar_b = dir.path().join("other-driver.jar");
    let not_jar = dir.path().join("postgresql-42.7.13.zip");
    std::fs::write(&jar_a, b"PK\x03\x04").expect("write dummy jar_a");
    std::fs::write(&jar_b, b"PK\x03\x04").expect("write dummy jar_b");
    std::fs::write(&not_jar, b"PK\x03\x04").expect("write dummy zip");

    assert!(validate_driver_jar(None).is_err());
    assert!(validate_driver_jar(Some("")).is_err());
    assert!(validate_driver_jar(Some("   ")).is_err());
    assert!(validate_driver_jar(Some(dir.path().to_str().unwrap())).is_err());
    assert!(validate_driver_jar(Some(not_jar.to_str().unwrap())).is_err());
    assert!(validate_driver_jar(Some("/nonexistent/postgresql-42.7.13.jar")).is_err());

    let multi_colon = format!("{}:{}", jar_a.display(), jar_b.display());
    assert!(validate_driver_jar(Some(&multi_colon)).is_err());
    let multi_semi = format!("{};{}", jar_a.display(), jar_b.display());
    assert!(validate_driver_jar(Some(&multi_semi)).is_err());
    let glob_path = format!("{}/*.jar", dir.path().display());
    assert!(validate_driver_jar(Some(&glob_path)).is_err());

    let validated = validate_driver_jar(Some(jar_a.to_str().unwrap())).expect("valid single jar");
    assert_eq!(validated, jar_a);
}

#[test]
fn pg19_jdbc_command_construction() {
    assert_eq!(resolve_java_executable(None), "java");
    assert_eq!(resolve_java_executable(Some("   ")), "java");
    assert_eq!(
        resolve_java_executable(Some("/opt/jdk/bin/java")),
        "/opt/jdk/bin/java"
    );

    let dir = tempfile::tempdir().expect("create tempdir for command construction test");
    let jar_path = dir.path().join("postgresql-42.7.13.jar");
    std::fs::write(&jar_path, b"PK\x03\x04").expect("write dummy jar");
    let workflow_path = jdbc_workflow_source_path();

    for slug in JDBC_CASE_SLUGS {
        let cmd = build_jdbc_command("/opt/jdk/bin/java", &jar_path, &workflow_path, slug)
            .expect("build command for valid slug");
        assert_eq!(cmd.get_program(), "/opt/jdk/bin/java");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args.len(), 5);
        assert_eq!(args[0], "--class-path");
        assert_eq!(args[1], jar_path.as_os_str());
        assert_eq!(args[2], workflow_path.as_os_str());
        assert_eq!(args[3], "--case");
        assert_eq!(args[4], slug);
    }

    assert!(build_jdbc_command("java", &jar_path, &workflow_path, "unknown_case").is_err());
}
