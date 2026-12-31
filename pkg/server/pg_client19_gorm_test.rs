// Copyright 2026 AsterSQL.
//! Real GORM v1.25.12 + postgres dialector v1.5.9 + pgx/v5 v5.5.5 client workflow tests
//! for Tasks 21-25 against both PostgreSQL 18.6 reference and AsterSQL (`local` / `tikv`).

use crate::pg_client19_support_test::Pg19Harness;
use std::path::{Path, PathBuf};
use std::process::Command;

const GORM_CASE_SLUGS: [&str; 5] = [
    "insert_read",
    "update_empty",
    "rollback",
    "error_recovery",
    "pool_cleanup",
];

const LOCKED_GORM_DEPS: [&str; 3] = [
    "gorm.io/gorm v1.25.12",
    "gorm.io/driver/postgres v1.5.9",
    "github.com/jackc/pgx/v5 v5.5.5",
];

fn gorm_fixture_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/pg19_gorm"))
}

fn resolve_go_binary(runtime_path: Option<&str>) -> &str {
    runtime_path
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("go")
}

fn build_gorm_command(go_bin: &str, fixture_dir: &Path, case_slug: &str) -> Command {
    let mut cmd = Command::new(go_bin);
    cmd.current_dir(fixture_dir)
        .arg("run")
        .arg("-mod=readonly")
        .arg(".")
        .arg("--case")
        .arg(case_slug);
    cmd
}

fn run_gorm_case(case_slug: &str) {
    let harness = Pg19Harness::start("gorm", case_slug);
    let go_bin = resolve_go_binary(harness.config.runtime_path.as_deref());
    let fixture_dir = gorm_fixture_dir();
    let cmd = build_gorm_command(go_bin, &fixture_dir, case_slug);
    harness.run_command_and_verify(cmd);
}

#[test]
fn pg19_gorm_insert_read() {
    run_gorm_case("insert_read");
}

#[test]
fn pg19_gorm_update_empty() {
    run_gorm_case("update_empty");
}

#[test]
fn pg19_gorm_rollback() {
    run_gorm_case("rollback");
}

#[test]
fn pg19_gorm_error_recovery() {
    run_gorm_case("error_recovery");
}

#[test]
fn pg19_gorm_pool_cleanup() {
    run_gorm_case("pool_cleanup");
}

#[test]
fn pg19_gorm_fixture_files_and_locked_versions() {
    assert_eq!(
        GORM_CASE_SLUGS,
        [
            "insert_read",
            "update_empty",
            "rollback",
            "error_recovery",
            "pool_cleanup",
        ]
    );

    let fixture_dir = gorm_fixture_dir();
    let go_mod_path = fixture_dir.join("go.mod");
    let go_sum_path = fixture_dir.join("go.sum");
    let main_go_path = fixture_dir.join("main.go");

    assert!(
        go_mod_path.is_file(),
        "missing GORM fixture go.mod at {}",
        go_mod_path.display()
    );
    assert!(
        go_sum_path.is_file(),
        "missing GORM fixture go.sum at {}",
        go_sum_path.display()
    );
    assert!(
        main_go_path.is_file(),
        "missing GORM fixture main.go at {}",
        main_go_path.display()
    );

    let go_mod = std::fs::read_to_string(&go_mod_path).expect("read pg19_gorm/go.mod");
    for dep in LOCKED_GORM_DEPS {
        assert!(
            go_mod.contains(dep),
            "pg19_gorm/go.mod must lock dependency {dep:?}"
        );
    }

    let go_sum = std::fs::read_to_string(&go_sum_path).expect("read pg19_gorm/go.sum");
    for dep in LOCKED_GORM_DEPS {
        assert!(
            go_sum.contains(&format!("{dep} h1:")),
            "pg19_gorm/go.sum must include zip hash for {dep:?}"
        );
        assert!(
            go_sum.contains(&format!("{dep}/go.mod h1:")),
            "pg19_gorm/go.sum must include go.mod hash for {dep:?}"
        );
    }
}

#[test]
fn pg19_gorm_command_construction_and_runtime_resolution() {
    assert_eq!(resolve_go_binary(None), "go");
    assert_eq!(resolve_go_binary(Some("   ")), "go");
    assert_eq!(
        resolve_go_binary(Some("/usr/local/go/bin/go")),
        "/usr/local/go/bin/go"
    );

    let fixture_dir = gorm_fixture_dir();
    for slug in GORM_CASE_SLUGS {
        let cmd = build_gorm_command("go", &fixture_dir, slug);
        assert_eq!(cmd.get_program().to_string_lossy(), "go");
        assert_eq!(cmd.get_current_dir(), Some(fixture_dir.as_path()));
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["run", "-mod=readonly", ".", "--case", slug]);
    }
}
