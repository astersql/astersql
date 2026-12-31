// Copyright 2026 AsterSQL.
//! PG19 real-client DataGrip end-to-end tests (Tasks 18–20).
//!
//! Covers real DataGrip 2025.1.3 (build 251.26094.87) + pgJDBC 42.7.13 introspection
//! refresh workflows across three isolated scenarios:
//! - `pg19_datagrip_add_column`: `ALTER TABLE T ADD COLUMN extra integer`
//! - `pg19_datagrip_rename_column`: `ADD COLUMN extra integer` + `RENAME COLUMN note TO label`
//! - `pg19_datagrip_index_identity`: PK `(id)` and composite UNIQUE/index `(label, id)` order,
//!   `reloid`/`attnum` mapping, full two-refresh UI evidence, and datasource restoration.
//!
//! Each scenario spawns `pkg/server/testdata/pg19_datagrip.py` under `Pg19Harness` and
//! enforces three-layer correlation (true metadata -> catalog response -> real UI evidence).
//! Missing or incomplete UI evidence ALWAYS fails closed and is never treated as a pass.

use crate::pg_client19_support_test::{Pg19Harness, validate_summary_value};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const DATAGRIP_CASES: &[&str] = &["add_column", "rename_column", "index_identity"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataGripFaultLayer {
    None,
    MetadataLayer,
    CatalogLayer,
    UiCacheOrRegistrationLayer,
    UiEvidenceMissingBlocked,
}

impl DataGripFaultLayer {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::MetadataLayer => "metadata_layer",
            Self::CatalogLayer => "catalog_layer",
            Self::UiCacheOrRegistrationLayer => "ui_cache_or_registration_layer",
            Self::UiEvidenceMissingBlocked => "ui_evidence_missing_blocked",
        }
    }
}

fn datagrip_case_id(case_slug: &str) -> String {
    format!("pg19_datagrip_{case_slug}")
}

fn datagrip_required_steps(case_slug: &str) -> &'static [&'static str] {
    match case_slug {
        "add_column" => &["initial", "post_add"],
        "rename_column" | "index_identity" => &["initial", "post_add", "post_rename"],
        other => panic!("unknown PG19 DataGrip case slug: {other}"),
    }
}

fn datagrip_script_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pg19_datagrip.py")
}

fn datagrip_workflow_doc_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("pg19_datagrip_workflow.md")
}

fn run_datagrip_case(case_slug: &str) {
    assert!(
        DATAGRIP_CASES.contains(&case_slug),
        "unknown PG19 DataGrip case slug: {case_slug}"
    );
    let harness = Pg19Harness::start("datagrip", case_slug);
    let mut cmd = Command::new("python3");
    cmd.arg("-E")
        .arg(datagrip_script_path())
        .arg("--case")
        .arg(case_slug)
        .env("LC_ALL", "C")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    harness.run_command_and_verify(cmd);
}

/// Evaluates the three-layer DataGrip correlation contract:
/// Layer 1 (committed true metadata) -> Layer 2 (DataGrip catalog response) -> Layer 3 (real UI evidence).
fn evaluate_three_layer_correlation(
    case_slug: &str,
    correlation: &Value,
) -> Result<DataGripFaultLayer, String> {
    let obj = correlation
        .as_object()
        .ok_or_else(|| "correlation payload must be a JSON object".to_string())?;
    let required_steps = datagrip_required_steps(case_slug);

    let layer1_ok = obj
        .get("layer1_metadata")
        .and_then(|v| v.get("passed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !layer1_ok {
        return Ok(DataGripFaultLayer::MetadataLayer);
    }

    let layer2_ok = obj
        .get("layer2_catalog")
        .and_then(|v| v.get("passed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !layer2_ok {
        return Ok(DataGripFaultLayer::CatalogLayer);
    }

    let Some(layer3) = obj.get("layer3_ui").and_then(Value::as_object) else {
        return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
    };

    let marker_present = layer3
        .get("marker_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let same_session = layer3
        .get("same_ide_session")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let restarted_ide = layer3
        .get("restarted_ide")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let cleared_cache = layer3
        .get("cleared_cache")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let recreated_datasource = layer3
        .get("recreated_datasource")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if !marker_present || !same_session || restarted_ide || cleared_cache || recreated_datasource {
        return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
    }

    let Some(steps) = layer3.get("steps").and_then(Value::as_object) else {
        return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
    };

    let mut seen_screenshots = BTreeSet::new();
    let mut seen_ax_trees = BTreeSet::new();
    for step in required_steps {
        let Some(entry) = steps.get(*step).and_then(Value::as_object) else {
            return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
        };
        let screenshot = entry
            .get("screenshot_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let ax_tree = entry
            .get("ax_tree_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let object_path = entry
            .get("object_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let screenshot_exists = entry
            .get("screenshot_exists")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ax_tree_exists = entry
            .get("ax_tree_exists")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if screenshot.is_empty()
            || ax_tree.is_empty()
            || object_path.is_empty()
            || !screenshot_exists
            || !ax_tree_exists
        {
            return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
        }
        // Every step must have distinct screenshots and AX trees; retaining only the final capture is forbidden.
        if !seen_screenshots.insert(screenshot.to_string())
            || !seen_ax_trees.insert(ax_tree.to_string())
        {
            return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
        }
    }

    if case_slug == "index_identity" {
        let cleanup_restored = layer3
            .get("datasource_cleanup")
            .and_then(|v| v.get("config_restored"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let datasource_removed = layer3
            .get("datasource_cleanup")
            .and_then(|v| v.get("datasource_removed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !cleanup_restored || !datasource_removed {
            return Ok(DataGripFaultLayer::UiEvidenceMissingBlocked);
        }
    }

    let matches_catalog = layer3
        .get("matches_catalog")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !matches_catalog {
        return Ok(DataGripFaultLayer::UiCacheOrRegistrationLayer);
    }

    Ok(DataGripFaultLayer::None)
}

/// Validates a DataGrip summary.json payload, ensuring missing UI evidence can never pass.
fn validate_datagrip_summary(summary: &Value, expected_case_id: &str) -> Result<(), String> {
    validate_summary_value(summary, expected_case_id)?;
    let obj = summary
        .as_object()
        .ok_or_else(|| "summary must be a JSON object".to_string())?;
    let ui_verified = obj
        .get("ui_evidence_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ui_verified {
        return Err(
            "DataGrip summary cannot pass when ui_evidence_verified is false or absent".into(),
        );
    }
    let fault_layer = obj
        .get("fault_layer")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if fault_layer != DataGripFaultLayer::None.as_str() {
        return Err(format!(
            "DataGrip summary cannot pass with non-none fault_layer={fault_layer:?}"
        ));
    }
    Ok(())
}

#[test]
fn pg19_datagrip_add_column() {
    run_datagrip_case("add_column");
}

#[test]
fn pg19_datagrip_rename_column() {
    run_datagrip_case("rename_column");
}

#[test]
fn pg19_datagrip_index_identity() {
    run_datagrip_case("index_identity");
}

#[test]
fn pg19_datagrip_unit_case_slugs_and_assets_exist() {
    assert_eq!(
        DATAGRIP_CASES,
        &["add_column", "rename_column", "index_identity"][..]
    );
    assert_eq!(datagrip_case_id("add_column"), "pg19_datagrip_add_column");
    assert_eq!(
        datagrip_case_id("rename_column"),
        "pg19_datagrip_rename_column"
    );
    assert_eq!(
        datagrip_case_id("index_identity"),
        "pg19_datagrip_index_identity"
    );
    assert_eq!(
        datagrip_required_steps("add_column"),
        &["initial", "post_add"][..]
    );
    assert_eq!(
        datagrip_required_steps("rename_column"),
        &["initial", "post_add", "post_rename"][..]
    );
    assert_eq!(
        datagrip_required_steps("index_identity"),
        &["initial", "post_add", "post_rename"][..]
    );

    let script_path = datagrip_script_path();
    assert!(
        script_path.is_file(),
        "expected DataGrip harness script at {}",
        script_path.display()
    );
    let script_src = std::fs::read_to_string(&script_path).expect("read pg19_datagrip.py");
    assert!(script_src.starts_with("# Copyright 2026 AsterSQL."));
    for slug in DATAGRIP_CASES {
        assert!(
            script_src.contains(slug),
            "pg19_datagrip.py missing case slug {slug}"
        );
    }
    assert!(script_src.contains("2025.1.3"));
    assert!(script_src.contains("251.26094.87"));
    assert!(script_src.contains("42.7.13"));
    assert!(script_src.contains("ui_evidence_missing_blocked"));

    let doc_path = datagrip_workflow_doc_path();
    assert!(
        doc_path.is_file(),
        "expected DataGrip workflow doc at {}",
        doc_path.display()
    );
    let doc_src = std::fs::read_to_string(&doc_path).expect("read pg19_datagrip_workflow.md");
    assert!(doc_src.contains("251.26094.87"));
    assert!(doc_src.contains("42.7.13"));
    assert!(doc_src.contains("pg19_datagrip_add_column"));
    assert!(doc_src.contains("pg19_datagrip_rename_column"));
    assert!(doc_src.contains("pg19_datagrip_index_identity"));
}

#[test]
fn pg19_datagrip_unit_three_layer_correlation_contract() {
    let complete_three_step = json!({
        "layer1_metadata": { "passed": true },
        "layer2_catalog": { "passed": true },
        "layer3_ui": {
            "marker_present": true,
            "same_ide_session": true,
            "restarted_ide": false,
            "cleared_cache": false,
            "recreated_datasource": false,
            "matches_catalog": true,
            "datasource_cleanup": {
                "config_restored": true,
                "datasource_removed": true,
            },
            "steps": {
                "initial": {
                    "screenshot_path": "/evidence/01_initial.png",
                    "ax_tree_path": "/evidence/01_initial.ax.json",
                    "object_path": "ds/db/public/tables/t_run1",
                    "screenshot_exists": true,
                    "ax_tree_exists": true,
                },
                "post_add": {
                    "screenshot_path": "/evidence/02_post_add.png",
                    "ax_tree_path": "/evidence/02_post_add.ax.json",
                    "object_path": "ds/db/public/tables/t_run1",
                    "screenshot_exists": true,
                    "ax_tree_exists": true,
                },
                "post_rename": {
                    "screenshot_path": "/evidence/03_post_rename.png",
                    "ax_tree_path": "/evidence/03_post_rename.ax.json",
                    "object_path": "ds/db/public/tables/t_run1",
                    "screenshot_exists": true,
                    "ax_tree_exists": true,
                },
            },
        },
    });
    assert_eq!(
        evaluate_three_layer_correlation("index_identity", &complete_three_step).unwrap(),
        DataGripFaultLayer::None
    );
    assert_eq!(
        evaluate_three_layer_correlation("rename_column", &complete_three_step).unwrap(),
        DataGripFaultLayer::None
    );
    assert_eq!(
        evaluate_three_layer_correlation("add_column", &complete_three_step).unwrap(),
        DataGripFaultLayer::None
    );

    // Layer 1 failure takes precedence.
    let mut meta_fail = complete_three_step.clone();
    meta_fail["layer1_metadata"]["passed"] = json!(false);
    assert_eq!(
        evaluate_three_layer_correlation("add_column", &meta_fail).unwrap(),
        DataGripFaultLayer::MetadataLayer
    );

    // Layer 1 OK, Layer 2 fails -> catalog_layer.
    let mut catalog_fail = complete_three_step.clone();
    catalog_fail["layer2_catalog"]["passed"] = json!(false);
    assert_eq!(
        evaluate_three_layer_correlation("rename_column", &catalog_fail).unwrap(),
        DataGripFaultLayer::CatalogLayer
    );

    // Layer 1 & 2 OK, UI disagrees with catalog -> ui_cache_or_registration_layer.
    let mut ui_mismatch = complete_three_step.clone();
    ui_mismatch["layer3_ui"]["matches_catalog"] = json!(false);
    assert_eq!(
        evaluate_three_layer_correlation("index_identity", &ui_mismatch).unwrap(),
        DataGripFaultLayer::UiCacheOrRegistrationLayer
    );

    // Missing intermediate post_add step in rename_column -> ui_evidence_missing_blocked.
    let mut missing_intermediate = complete_three_step.clone();
    missing_intermediate["layer3_ui"]["steps"]
        .as_object_mut()
        .unwrap()
        .remove("post_add");
    assert_eq!(
        evaluate_three_layer_correlation("rename_column", &missing_intermediate).unwrap(),
        DataGripFaultLayer::UiEvidenceMissingBlocked
    );

    // Reusing the same screenshot across post_add and post_rename -> ui_evidence_missing_blocked.
    let mut reused_capture = complete_three_step.clone();
    reused_capture["layer3_ui"]["steps"]["post_add"]["screenshot_path"] =
        json!("/evidence/03_post_rename.png");
    assert_eq!(
        evaluate_three_layer_correlation("rename_column", &reused_capture).unwrap(),
        DataGripFaultLayer::UiEvidenceMissingBlocked
    );

    // Clearing IDE cache or restarting IDE invalidates session continuity -> blocked.
    let mut cleared_cache = complete_three_step.clone();
    cleared_cache["layer3_ui"]["cleared_cache"] = json!(true);
    assert_eq!(
        evaluate_three_layer_correlation("add_column", &cleared_cache).unwrap(),
        DataGripFaultLayer::UiEvidenceMissingBlocked
    );

    // Missing datasource restoration in index_identity -> blocked.
    let mut no_ds_cleanup = complete_three_step.clone();
    no_ds_cleanup["layer3_ui"]["datasource_cleanup"]["datasource_removed"] = json!(false);
    assert_eq!(
        evaluate_three_layer_correlation("index_identity", &no_ds_cleanup).unwrap(),
        DataGripFaultLayer::UiEvidenceMissingBlocked
    );
}

#[test]
fn pg19_datagrip_unit_missing_ui_evidence_never_passes() {
    let missing_marker = json!({
        "layer1_metadata": { "passed": true },
        "layer2_catalog": { "passed": true },
        "layer3_ui": {
            "marker_present": false,
            "same_ide_session": false,
            "restarted_ide": false,
            "cleared_cache": false,
            "recreated_datasource": false,
            "matches_catalog": false,
            "steps": {},
        },
    });
    assert_eq!(
        evaluate_three_layer_correlation("add_column", &missing_marker).unwrap(),
        DataGripFaultLayer::UiEvidenceMissingBlocked
    );

    let valid_summary = json!({
        "case_id": "pg19_datagrip_add_column",
        "passed": true,
        "cleanup_ok": true,
        "ui_evidence_verified": true,
        "fault_layer": "none",
        "discovered": 1,
        "executed": 1,
        "effective": 1,
        "failed": 0,
        "exceptions": 0,
        "timeouts": 0,
        "skipped": 0,
        "assertions": 24,
    });
    assert!(validate_datagrip_summary(&valid_summary, "pg19_datagrip_add_column").is_ok());

    // Even if passed=true were forged, ui_evidence_verified=false MUST be rejected.
    let mut forged_without_ui = valid_summary.clone();
    forged_without_ui["ui_evidence_verified"] = json!(false);
    assert!(validate_datagrip_summary(&forged_without_ui, "pg19_datagrip_add_column").is_err());

    // Non-none fault_layer MUST be rejected.
    let mut blocked_fault = valid_summary.clone();
    blocked_fault["fault_layer"] = json!("ui_evidence_missing_blocked");
    assert!(validate_datagrip_summary(&blocked_fault, "pg19_datagrip_add_column").is_err());

    // Standard fail-closed summary rejection for blocked runs (passed=false, failed=1).
    let blocked_summary = json!({
        "case_id": "pg19_datagrip_add_column",
        "passed": false,
        "cleanup_ok": true,
        "ui_evidence_verified": false,
        "fault_layer": "ui_evidence_missing_blocked",
        "discovered": 1,
        "executed": 1,
        "effective": 0,
        "failed": 1,
        "exceptions": 0,
        "timeouts": 0,
        "skipped": 0,
        "assertions": 18,
    });
    assert!(validate_summary_value(&blocked_summary, "pg19_datagrip_add_column").is_err());
    assert!(validate_datagrip_summary(&blocked_summary, "pg19_datagrip_add_column").is_err());
}
