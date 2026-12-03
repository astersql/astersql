// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::path::Path;

use astersql_testkit::TestKit;
use astersql_testkit::mockstore::CreateMockStoreAndDomain;
use astersql_testkit::testdata::{ConvertRowsToStrings, Record, TestData};
use serde_json::json;

use super::cbo_test::load_fixture_stats;

#[test]
fn TestClusteredIndexPlansWithStats() {
    // The mock store disables periodic statistics refresh, and the fixture
    // loader publishes into the statistics cache synchronously.
    let (store, domain) = CreateMockStoreAndDomain();
    let mut tk = TestKit::new(store);
    tk.MustExec("set @@tidb_enable_outer_join_reorder = true", Vec::new());

    let schemas = [
        ("with_cluster_index", "clustered"),
        ("wout_cluster_index", "nonclustered"),
    ];
    for (schema, primary_key) in schemas {
        tk.MustExec(&format!("create database {schema}"), Vec::new());
        tk.MustExec(&format!("use {schema}"), Vec::new());
        tk.MustExec(
            &format!(
                "create table tbl_0 (
                    col_0 decimal not null,
                    col_1 blob(207),
                    col_2 text,
                    col_3 datetime default '1986-07-01',
                    col_4 bigint unsigned default 1504335725690712365,
                    primary key idx_0 (col_3, col_2(1), col_1(6)) {primary_key},
                    key idx_1 (col_3),
                    unique key idx_2 (col_3),
                    unique key idx_3 (col_0),
                    key idx_4 (col_1(1), col_2(1)),
                    key idx_5 (col_2(1))
                )"
            ),
            Vec::new(),
        );
        tk.MustExec(
            &format!(
                "create table tbl_2 (
                    col_10 datetime default '1976-05-11',
                    col_11 datetime,
                    col_12 float,
                    col_13 double(56,29) default 18.0118,
                    col_14 char not null,
                    primary key idx_8 (col_14, col_13, col_10) {primary_key},
                    key idx_9 (col_11)
                )"
            ),
            Vec::new(),
        );
    }

    // Building the second schema can replace cache entries populated for the
    // first schema. Load all fixtures after both schemas have finished DDL.
    let tables = [("tbl_0", 2244), ("tbl_2", 4673)];
    for (schema, _) in schemas {
        for (table, _) in tables {
            load_fixture_stats(&domain, &format!("{schema}_{table}.json"));
        }
    }

    let stats_context = domain.stats_context();
    for (schema, _) in schemas {
        for (table, row_count) in tables {
            let table_info = domain
                .table_by_name(schema, table)
                .unwrap_or_else(|error| panic!("metadata for {schema}.{table}: {error}"));
            let stats = stats_context
                .physical_stats(table_info.ID)
                .unwrap_or_else(|| panic!("missing statistics for {schema}.{table}"));
            assert!(!stats.pseudo && stats.initialized, "{schema}.{table}");
            assert_eq!(stats.realtime_count, row_count, "{schema}.{table}");
        }
    }

    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut suite = TestData::load(directory, "clustered_index").expect("load clustered_index");
    let name = "TestClusteredIndexPlansWithStats";
    let (input, mut output) = suite.LoadTestCasesByName(name, false).expect("load cases");
    let input: Vec<String> = serde_json::from_value(input).expect("SQL fixtures");
    let expected = output.as_array_mut().expect("plan fixtures");
    assert_eq!(input.len(), 18);
    assert_eq!(expected.len(), input.len());

    let record = Record();
    let mut mismatches = Vec::new();
    for (sql, expected) in input.iter().zip(expected.iter_mut()) {
        let rows = match tk.Query(sql, Vec::new()) {
            Ok(rows) => rows.string_rows(),
            Err(error) => {
                mismatches.push(format!("{sql}\nquery failed: {error}"));
                continue;
            }
        };
        let plan = ConvertRowsToStrings(&rows);
        if record {
            *expected = json!({ "SQL": sql, "Plan": plan });
        }
        assert_eq!(expected["SQL"].as_str(), Some(sql.as_str()));
        let expected_plan: Vec<String> =
            serde_json::from_value(expected["Plan"].clone()).expect("expected plan rows");
        if plan != expected_plan {
            mismatches.push(format!(
                "{sql}\nexpected: {expected_plan:?}\nactual:   {plan:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{}/{} queries failed or returned a different plan tree:\n{}",
        mismatches.len(),
        input.len(),
        mismatches.join("\n\n"),
    );
    let quoted_format_sql = input[0].replacen("'plan_tree'", "\"PLAN_TREE\"", 1);
    let quoted_format_plan =
        ConvertRowsToStrings(&tk.MustQuery(&quoted_format_sql, Vec::new()).Rows());
    let expected_plan: Vec<String> =
        serde_json::from_value(expected[0]["Plan"].clone()).expect("expected plan rows");
    assert_eq!(quoted_format_plan, expected_plan, "{quoted_format_sql}");

    if record {
        suite
            .RecordTestCasesByName(name, output, false)
            .expect("record clustered_index plans");
        suite.flush().expect("write clustered_index plans");
    }
}
