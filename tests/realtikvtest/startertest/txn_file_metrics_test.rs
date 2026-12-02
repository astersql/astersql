// Copyright 2026 AsterSQL.

use super::run_go_scenario;

#[test]
fn test_read_txn_file_counters() {
    let stdout = run_go_scenario("TestReadTxnFileCounters");
    for family in [
        "tikv_client_go_txn_file_requests",
        "tidb_tikvclient_txn_file_requests",
    ] {
        let pass = format!("--- PASS: TestReadTxnFileCounters/{family} (");
        assert!(
            stdout
                .lines()
                .any(|line| line.trim_start().starts_with(&pass)),
            "transaction-file counter scenario did not pass for {family}\n{stdout}"
        );
    }
}
