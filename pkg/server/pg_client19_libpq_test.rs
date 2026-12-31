// Copyright 2026 AsterSQL.
//! Real external libpq 18 end-to-end client workflow tests (PG19 Tasks 1–7).
//!
//! Each business test runs against both a real PostgreSQL 18.6 reference server
//! (`reference_dsn`) and AsterSQL (`PG19_BACKEND=local` or `PG19_BACKEND=tikv`),
//! driving the real system `libpq` shared library via `testdata/pg19_libpq.py`
//! under `Pg19Harness` with same-server MySQL health checks and strict cleanup.

use crate::pg_client19_support_test::Pg19Harness;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

const LIBPQ_CLIENT_FAMILY: &str = "libpq";
const LIBPQ_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg19_libpq.py");
const LIBPQ_WORKFLOW_DOC: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg19_libpq_workflow.md");

const LIBPQ_CASE_SLUGS: [&str; 7] = [
    "insert_read",
    "null_metadata",
    "update_delete",
    "commit",
    "rollback",
    "error_recovery",
    "protocol_formats",
];

fn build_libpq_command(case_slug: &str) -> Command {
    let mut cmd = Command::new("python3");
    cmd.env("LC_ALL", "C")
        .arg("-E")
        .arg(LIBPQ_SCRIPT)
        .arg("--case")
        .arg(case_slug);
    cmd
}

fn run_libpq_case(case_slug: &str) {
    let harness = Pg19Harness::start(LIBPQ_CLIENT_FAMILY, case_slug);
    let cmd = build_libpq_command(case_slug);
    harness.run_command_and_verify(cmd);
}

#[test]
fn pg19_libpq_insert_read() {
    run_libpq_case("insert_read");
}

#[test]
fn pg19_libpq_null_metadata() {
    run_libpq_case("null_metadata");
}

#[test]
fn pg19_libpq_update_delete() {
    run_libpq_case("update_delete");
}

#[test]
fn pg19_libpq_commit() {
    run_libpq_case("commit");
}

#[test]
fn pg19_libpq_rollback() {
    run_libpq_case("rollback");
}

#[test]
fn pg19_libpq_error_recovery() {
    run_libpq_case("error_recovery");
}

#[test]
fn pg19_libpq_protocol_formats() {
    run_libpq_case("protocol_formats");
}

#[test]
fn pg19_libpq_case_list_and_slugs_are_complete() {
    let expected = [
        "insert_read",
        "null_metadata",
        "update_delete",
        "commit",
        "rollback",
        "error_recovery",
        "protocol_formats",
    ];
    assert_eq!(LIBPQ_CASE_SLUGS, expected);

    let unique: BTreeSet<&str> = LIBPQ_CASE_SLUGS.iter().copied().collect();
    assert_eq!(unique.len(), 7, "libpq case slugs must be unique");

    for slug in LIBPQ_CASE_SLUGS {
        assert!(
            !slug.is_empty()
                && slug
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "invalid PG19 libpq case slug: {slug:?}"
        );
        let case_id = format!("pg19_{LIBPQ_CLIENT_FAMILY}_{slug}");
        assert!(case_id.starts_with("pg19_libpq_"));
    }
}

#[test]
fn pg19_libpq_script_and_workflow_doc_exist() {
    let script_path = Path::new(LIBPQ_SCRIPT);
    assert!(
        script_path.is_file(),
        "missing libpq harness script at {}",
        script_path.display()
    );
    assert_eq!(
        script_path.file_name(),
        Some(OsStr::new("pg19_libpq.py")),
        "unexpected libpq script basename"
    );

    let doc_path = Path::new(LIBPQ_WORKFLOW_DOC);
    assert!(
        doc_path.is_file(),
        "missing libpq workflow doc at {}",
        doc_path.display()
    );
}

#[test]
fn pg19_libpq_command_construction() {
    for slug in LIBPQ_CASE_SLUGS {
        let cmd = build_libpq_command(slug);
        assert_eq!(cmd.get_program(), OsStr::new("python3"));

        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("-E"),
                OsStr::new(LIBPQ_SCRIPT),
                OsStr::new("--case"),
                OsStr::new(slug),
            ]
        );

        let lc_all = cmd
            .get_envs()
            .find(|(k, _)| *k == OsStr::new("LC_ALL"))
            .and_then(|(_, v)| v);
        assert_eq!(
            lc_all,
            Some(OsStr::new("C")),
            "LC_ALL=C must be configured for deterministic libpq execution"
        );
    }
}
