// Copyright 2026 AsterSQL.
//! PG19 real external `psql` client end-to-end tests (Tasks 8-11).
//!
//! Covers four real `psql` scenarios against both PostgreSQL 18.6 reference and
//! AsterSQL (`PG19_BACKEND=local` or `PG19_BACKEND=tikv`) via `Pg19Harness`:
//! - `pg19_psql_normal`      (Task 8: non-interactive `-f` script + outer barriers)
//! - `pg19_psql_error_exit`  (Task 9: intentional 23505 error + ON_ERROR_STOP exit 3)
//! - `pg19_psql_disconnect`  (Task 10: clean EOF & abrupt child SIGKILL rollback)
//! - `pg19_psql_interactive` (Task 11: real PTY interactive flow + same-session recovery)

use crate::pg_client19_support_test::Pg19Harness;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PsqlScenarioSpec {
    slug: &'static str,
    case_id: &'static str,
    sql_fixture: &'static str,
    interactive_pty: bool,
    uses_script_flag: bool,
    expected_exit_code: i32,
    summary: &'static str,
}

const PSQL_SCENARIOS: [PsqlScenarioSpec; 4] = [
    PsqlScenarioSpec {
        slug: "normal",
        case_id: "pg19_psql_normal",
        sql_fixture: "pg19_psql_normal.sql",
        interactive_pty: false,
        uses_script_flag: true,
        expected_exit_code: 0,
        summary: "Non-interactive -f script with response-driven outer observer barriers",
    },
    PsqlScenarioSpec {
        slug: "error_exit",
        case_id: "pg19_psql_error_exit",
        sql_fixture: "pg19_psql_error_exit.sql",
        interactive_pty: false,
        uses_script_flag: true,
        expected_exit_code: 3,
        summary: "Non-interactive -f ON_ERROR_STOP=1 duplicate PK 23505 exiting 3",
    },
    PsqlScenarioSpec {
        slug: "disconnect",
        case_id: "pg19_psql_disconnect",
        sql_fixture: "pg19_psql_disconnect.sql",
        interactive_pty: false,
        uses_script_flag: true,
        expected_exit_code: 0,
        summary: "Dedicated psql clean EOF and abrupt SIGKILL rollback verification",
    },
    PsqlScenarioSpec {
        slug: "interactive",
        case_id: "pg19_psql_interactive",
        sql_fixture: "pg19_psql_interactive.sql",
        interactive_pty: true,
        uses_script_flag: false,
        expected_exit_code: 0,
        summary: "Real PTY interactive flow + ON_ERROR_STOP prompt retention and ROLLBACK recovery",
    },
];

const PSQL_FIXED_FLAGS: [&str; 16] = [
    "-X",
    "-w",
    "-v",
    "ON_ERROR_STOP=1",
    "-v",
    "ON_ERROR_ROLLBACK=off",
    "-v",
    "AUTOCOMMIT=on",
    "-v",
    "VERBOSITY=verbose",
    "-P",
    "pager=off",
    "-P",
    "format=unaligned",
    "-P",
    "null=<SQL_NULL>",
];

fn psql_testdata_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata")
}

fn psql_driver_path() -> PathBuf {
    psql_testdata_dir().join("pg19_psql.py")
}

fn build_psql_driver_command(case_slug: &str) -> Command {
    let mut cmd = Command::new("python3");
    cmd.arg("-E")
        .arg(psql_driver_path())
        .arg("--case")
        .arg(case_slug)
        .env("LC_ALL", "C");
    cmd
}

fn run_psql_case(case_slug: &str) {
    let harness = Pg19Harness::start("psql", case_slug);
    let cmd = build_psql_driver_command(case_slug);
    harness.run_command_and_verify(cmd);
}

#[test]
fn pg19_psql_normal() {
    run_psql_case("normal");
}

#[test]
fn pg19_psql_error_exit() {
    run_psql_case("error_exit");
}

#[test]
fn pg19_psql_disconnect() {
    run_psql_case("disconnect");
}

#[test]
fn pg19_psql_interactive() {
    run_psql_case("interactive");
}

#[test]
fn pg19_psql_unit_case_slugs_and_metadata() {
    let expected_slugs = ["normal", "error_exit", "disconnect", "interactive"];
    let actual_slugs: Vec<&str> = PSQL_SCENARIOS.iter().map(|s| s.slug).collect();
    assert_eq!(actual_slugs, expected_slugs);

    let mut seen_case_ids = BTreeSet::new();
    let mut seen_fixtures = BTreeSet::new();
    for spec in &PSQL_SCENARIOS {
        assert_eq!(spec.case_id, format!("pg19_psql_{}", spec.slug));
        assert_eq!(spec.sql_fixture, format!("pg19_psql_{}.sql", spec.slug));
        assert!(!spec.summary.is_empty());
        assert!(seen_case_ids.insert(spec.case_id));
        assert!(seen_fixtures.insert(spec.sql_fixture));

        if spec.slug == "interactive" {
            assert!(spec.interactive_pty);
            assert!(!spec.uses_script_flag);
        } else {
            assert!(!spec.interactive_pty);
            assert!(spec.uses_script_flag);
        }

        if spec.slug == "error_exit" {
            assert_eq!(spec.expected_exit_code, 3);
        } else {
            assert_eq!(spec.expected_exit_code, 0);
        }
    }

    assert!(PSQL_FIXED_FLAGS.contains(&"-X"));
    assert!(PSQL_FIXED_FLAGS.contains(&"-w"));
    assert!(PSQL_FIXED_FLAGS.contains(&"ON_ERROR_STOP=1"));
    assert!(PSQL_FIXED_FLAGS.contains(&"ON_ERROR_ROLLBACK=off"));
    assert!(PSQL_FIXED_FLAGS.contains(&"AUTOCOMMIT=on"));
    assert!(PSQL_FIXED_FLAGS.contains(&"VERBOSITY=verbose"));
    assert!(PSQL_FIXED_FLAGS.contains(&"pager=off"));
    assert!(PSQL_FIXED_FLAGS.contains(&"format=unaligned"));
    assert!(PSQL_FIXED_FLAGS.contains(&"null=<SQL_NULL>"));
    assert!(!PSQL_FIXED_FLAGS.contains(&"-1"));
    assert!(!PSQL_FIXED_FLAGS.contains(&"--single-transaction"));
}

#[test]
fn pg19_psql_unit_driver_and_sql_fixtures_exist() {
    let dir = psql_testdata_dir();
    let driver = psql_driver_path();
    assert!(
        driver.is_file(),
        "missing psql driver script at {}",
        driver.display()
    );
    let driver_src = std::fs::read_to_string(&driver).expect("read pg19_psql.py");
    assert!(driver_src.starts_with("# Copyright 2026 AsterSQL."));
    for flag in [
        "ON_ERROR_STOP=1",
        "ON_ERROR_ROLLBACK=off",
        "AUTOCOMMIT=on",
        "VERBOSITY=verbose",
        "pager=off",
        "format=unaligned",
        "null=<SQL_NULL>",
    ] {
        assert!(
            driver_src.contains(flag),
            "pg19_psql.py must declare fixed psql flag {flag}"
        );
    }

    let workflow_doc = dir.join("pg19_psql_workflow.md");
    assert!(
        workflow_doc.is_file(),
        "missing psql workflow doc at {}",
        workflow_doc.display()
    );

    for spec in &PSQL_SCENARIOS {
        let fixture = dir.join(spec.sql_fixture);
        assert!(
            fixture.is_file(),
            "missing SQL fixture {} at {}",
            spec.sql_fixture,
            fixture.display()
        );
        let sql = std::fs::read_to_string(&fixture).expect("read SQL fixture");
        assert!(
            sql.contains(":pg19_table"),
            "SQL fixture {} must parameterize table via :pg19_table",
            spec.sql_fixture
        );
        assert!(
            sql.contains("CREATE TABLE :pg19_table"),
            "SQL fixture {} must create run table outside transaction",
            spec.sql_fixture
        );
    }
}

#[test]
fn pg19_psql_unit_command_builder_uses_isolated_python_and_c_locale() {
    let cmd = build_psql_driver_command("normal");
    assert_eq!(cmd.get_program(), OsStr::new("python3"));

    let args: Vec<&OsStr> = cmd.get_args().collect();
    assert_eq!(args.len(), 4);
    assert_eq!(args[0], OsStr::new("-E"));
    assert_eq!(args[1], psql_driver_path().as_os_str());
    assert_eq!(args[2], OsStr::new("--case"));
    assert_eq!(args[3], OsStr::new("normal"));

    let lc_all = cmd
        .get_envs()
        .find(|(k, _)| *k == OsStr::new("LC_ALL"))
        .and_then(|(_, v)| v);
    assert_eq!(lc_all, Some(OsStr::new("C")));
}
