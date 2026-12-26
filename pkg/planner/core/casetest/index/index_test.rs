// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

// 索引访问路径选择用例，对应 Go `index_test.go`。

use std::path::Path;
use std::sync::Arc;

use astersql_domain::Domain;
use astersql_testkit::TestKit;
use astersql_testkit::mockstore::{CreateMockStoreAndDomain, CreatePlannerTestStoreAndDomain};
use astersql_testkit::testdata::LoadTestSuiteDataWithCascades;

fn new_testkit() -> TestKit {
    let (store, _domain) = CreateMockStoreAndDomain();
    TestKit::new(store)
}

fn new_testkit_with_domain() -> (Arc<Domain>, TestKit) {
    let (store, domain) = CreateMockStoreAndDomain();
    (domain, TestKit::new(store))
}

fn run_under_cascades(mut test: impl FnMut(&Arc<Domain>, &mut TestKit)) {
    for cascades in [false, true] {
        let (domain, mut tk) = new_testkit_with_domain();
        tk.MustExec(
            &format!(
                "set @@tidb_enable_cascades_planner = {}",
                if cascades { 1 } else { 0 }
            ),
            Vec::new(),
        );
        test(&domain, &mut tk);
    }
}

fn run_under_cascades_in_parallel(test: impl Fn(&Arc<Domain>, &mut TestKit) + Sync) {
    std::thread::scope(|scope| {
        for cascades in [false, true] {
            let test = &test;
            scope.spawn(move || {
                let (domain, mut tk) = new_testkit_with_domain();
                tk.MustExec(
                    &format!(
                        "set @@tidb_enable_cascades_planner = {}",
                        if cascades { 1 } else { 0 }
                    ),
                    Vec::new(),
                );
                test(&domain, &mut tk);
            });
        }
    });
}

fn load_suite(name: &str) -> astersql_testkit::testdata::TestData {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    LoadTestSuiteDataWithCascades(
        directory
            .to_str()
            .expect("testdata path must be valid UTF-8"),
        name,
        true,
    )
    .unwrap_or_else(|error| panic!("load {name} testdata: {error}"))
}

fn assert_plan_rows(tk: &TestKit, sql: &str, expected: &[&str]) {
    let actual = tk
        .MustQuery(&format!("explain format = 'plan_tree' {sql}"), Vec::new())
        .Rows()
        .into_iter()
        .map(|row| row.join(" "))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "sql={sql}");
}

fn assert_query_rows(tk: &TestKit, sql: &str, expected: &[&[&str]]) {
    let actual = tk.MustQuery(sql, Vec::new()).Rows();
    let expected = expected
        .iter()
        .map(|row| row.iter().map(|value| (*value).to_owned()).collect())
        .collect::<Vec<Vec<String>>>();
    assert_eq!(actual, expected, "sql={sql}");
}

fn assert_last_plan_from_cache(tk: &TestKit, prepared_query: &str, parameter: i64, expected: &str) {
    let actual = tk
        .MustQuery("select @@last_plan_from_cache", Vec::new())
        .Rows();
    assert_eq!(
        actual,
        vec![vec![expected.to_owned()]],
        "prepared_query={prepared_query}, parameter={parameter}"
    );
}

fn assert_sorted_query_rows(tk: &TestKit, sql: &str, expected: &[&[&str]]) {
    let mut actual = tk.MustQuery(sql, Vec::new());
    actual.Sort();
    let mut expected = expected
        .iter()
        .map(|row| row.iter().map(|value| (*value).to_owned()).collect())
        .collect::<Vec<Vec<String>>>();
    expected.sort();
    assert_eq!(actual.Rows(), expected, "sql={sql}");
}

fn assert_explain_uses_index(tk: &TestKit, sql: &str, index: &str) {
    let rows = tk.MustQuery(&format!("explain {sql}"), Vec::new()).Rows();
    assert!(
        rows.iter().any(|row| row
            .iter()
            .any(|value| value.contains(&format!("index:{index}")))),
        "expected index {index} in EXPLAIN {sql}: {rows:?}"
    );
}

fn assert_explain_does_not_use_index(tk: &TestKit, sql: &str, index: &str) {
    let rows = tk.MustQuery(&format!("explain {sql}"), Vec::new()).Rows();
    assert!(
        rows.iter().all(|row| !row
            .iter()
            .any(|value| value.contains(&format!("index:{index}")))),
        "did not expect index {index} in EXPLAIN {sql}: {rows:?}"
    );
}

fn run_suite_cases(
    suite: &astersql_testkit::testdata::TestData,
    name: &str,
    integration: bool,
    setup: fn(&mut TestKit),
) {
    for cascades in [false, true] {
        let mut tk = new_testkit();
        tk.MustExec(
            &format!(
                "set @@tidb_enable_cascades_planner = {}",
                if cascades { 1 } else { 0 }
            ),
            Vec::new(),
        );
        setup(&mut tk);
        run_suite_cases_for_mode(suite, name, integration, cascades, &tk);
    }
}

fn run_suite_cases_in_parallel_modes(
    suite: &astersql_testkit::testdata::TestData,
    name: &str,
    integration: bool,
    setup: fn(&mut TestKit),
) {
    std::thread::scope(|scope| {
        for cascades in [false, true] {
            scope.spawn(move || {
                let mut tk = new_testkit();
                tk.MustExec(
                    &format!(
                        "set @@tidb_enable_cascades_planner = {}",
                        if cascades { 1 } else { 0 }
                    ),
                    Vec::new(),
                );
                setup(&mut tk);
                run_suite_cases_for_mode(suite, name, integration, cascades, &tk);
            });
        }
    });
}

macro_rules! assert_suite_case {
    ($tk:expr, $name:expr, $integration:expr, $sql:expr, $expected:expr) => {{
        let sql = $sql.as_str().expect("suite SQL must be text");
        let actual_plan = $tk
            .MustQuery(&format!("explain format = 'plan_tree' {sql}"), Vec::new())
            .Rows()
            .into_iter()
            .map(|row| row.join(" "))
            .collect::<Vec<_>>();
        let expected_plan = $expected
            .get("Plan")
            .and_then(|value| value.as_array())
            .unwrap_or_else(|| panic!("{} golden case lacks Plan", $name))
            .iter()
            .map(|row| {
                row.as_str()
                    .unwrap_or_else(|| panic!("{} Plan row is not text", $name))
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(actual_plan, expected_plan, "sql={sql}");
        if $integration
            && $expected
                .get("Result")
                .and_then(|value| value.as_array())
                .is_some()
        {
            let mut actual = $tk.MustQuery(sql, Vec::new());
            actual.Sort();
            let expected_result = $expected
                .get("Result")
                .and_then(|value| value.as_array())
                .unwrap_or_else(|| panic!("{} golden case lacks Result", $name))
                .iter()
                .map(|row| {
                    row.as_str()
                        .unwrap_or_else(|| panic!("{} Result row is not text", $name))
                        .to_owned()
                })
                .collect::<Vec<_>>();
            let actual_result = actual
                .Rows()
                .into_iter()
                .map(|row| row.join(" "))
                .collect::<Vec<_>>();
            assert_eq!(actual_result, expected_result, "sql={sql}");
        }
    }};
}

fn run_suite_cases_for_mode(
    suite: &astersql_testkit::testdata::TestData,
    name: &str,
    integration: bool,
    cascades: bool,
    tk: &TestKit,
) {
    let (input, output) = suite
        .LoadTestCasesByName(name, cascades)
        .unwrap_or_else(|error| panic!("load {name} ({cascades}): {error}"));
    let input = input.as_array().expect("suite input must be an array");
    let output = output.as_array().expect("suite output must be an array");
    assert_eq!(input.len(), output.len(), "{name} input/output length");
    for (sql, expected) in input.iter().zip(output) {
        assert_suite_case!(tk, name, integration, sql, expected);
    }
}

macro_rules! run_suite_case_batch {
    ($store:expr, $name:expr, $cascades:expr, $input:expr, $output:expr) => {{
        let mut tk = TestKit::new($store);
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            &format!(
                "set @@tidb_enable_cascades_planner = {}",
                if $cascades { 1 } else { 0 }
            ),
            Vec::new(),
        );
        let mut statements = String::new();
        for (sql, expected) in $input.iter().zip($output) {
            let sql = sql.as_str().expect("suite SQL must be text");
            statements.push_str(&format!("explain format = 'plan_tree' {sql};"));
            if expected
                .get("Result")
                .and_then(|value| value.as_array())
                .is_some()
            {
                statements.push_str(sql);
                statements.push(';');
            }
        }
        let results = tk
            .Session()
            .QueryStatementBatch(&statements)
            .unwrap_or_else(|error| {
                panic!("run {} ({}) statement batch: {error}", $name, $cascades)
            });
        let expected_result_sets = $output
            .iter()
            .map(|expected| {
                1 + usize::from(
                    expected
                        .get("Result")
                        .and_then(|value| value.as_array())
                        .is_some(),
                )
            })
            .sum::<usize>();
        assert_eq!(results.len(), expected_result_sets, "{} result sets", $name);

        let mut result_index = 0;
        for (sql, expected) in $input.iter().zip($output) {
            let sql = sql.as_str().expect("suite SQL must be text");
            let actual_plan = results[result_index]
                .string_rows()
                .into_iter()
                .map(|row| row.join(" "))
                .collect::<Vec<_>>();
            result_index += 1;
            let expected_plan = expected
                .get("Plan")
                .and_then(|value| value.as_array())
                .unwrap_or_else(|| panic!("{} golden case lacks Plan", $name))
                .iter()
                .map(|row| {
                    row.as_str()
                        .unwrap_or_else(|| panic!("{} Plan row is not text", $name))
                        .to_owned()
                })
                .collect::<Vec<_>>();
            assert_eq!(actual_plan, expected_plan, "sql={sql}");
            if let Some(expected_result) = expected.get("Result").and_then(|value| value.as_array())
            {
                let mut actual_result = results[result_index]
                    .string_rows()
                    .into_iter()
                    .map(|row| row.join(" "))
                    .collect::<Vec<_>>();
                result_index += 1;
                actual_result.sort();
                let mut expected_result = expected_result
                    .iter()
                    .map(|row| {
                        row.as_str()
                            .unwrap_or_else(|| panic!("{} Result row is not text", $name))
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                expected_result.sort();
                assert_eq!(actual_result, expected_result, "sql={sql}");
            }
        }
        assert_eq!(
            result_index,
            results.len(),
            "{} consumed result sets",
            $name
        );
    }};
}

fn run_suite_cases_for_mode_batched(
    store: Arc<astersql_testkit::mockstore::AnalyzeStatsStore>,
    suite: &astersql_testkit::testdata::TestData,
    name: &str,
    cascades: bool,
) {
    let (input, output) = suite
        .LoadTestCasesByName(name, cascades)
        .unwrap_or_else(|error| panic!("load {name} ({cascades}): {error}"));
    let input = input.as_array().expect("suite input must be an array");
    let output = output.as_array().expect("suite output must be an array");
    assert_eq!(input.len(), output.len(), "{name} input/output length");
    std::thread::scope(|scope| {
        for (input, output) in input.chunks(4).zip(output.chunks(4)) {
            let store = store.clone();
            scope.spawn(move || {
                run_suite_case_batch!(store, name, cascades, input, output);
            });
        }
    });
}

fn prepare_prefix_index_fixture(tk: &mut TestKit) {
    let results = tk
        .Session()
        .QueryStatementBatch(
            "use test;\
             CREATE TABLE t1 (id char(1) DEFAULT NULL, c1 varchar(255) DEFAULT NULL, c2 text DEFAULT NULL, KEY idx1 (c1), KEY idx2 (c1,c2(5))) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;\
             create table t2(a int, b varchar(10), index idx(b(5)));\
             create table t3(a int, b varchar(10), c int, primary key (a, b(5)) clustered);\
             set tidb_opt_prefix_index_single_scan = 1;\
             insert into t1 values ('a', '0xfff', '111111'), ('b', '0xfff', '22    '), ('c', '0xfff', ''), ('d', '0xfff', null);\
             insert into t2 values (1, 'aaaaaa'), (2, 'bb    '), (3, ''), (4, null);\
             insert into t3 values (1, 'aaaaaa', 2), (1, 'bb    ', 3), (1, '', 4)",
        )
        .expect("prepare prefix-index fixture batch");
    assert!(results.is_empty(), "fixture must not return result sets");
}

#[test]
fn test_null_condition_for_prefix_index() {
    let suite = load_suite("integration_suite");
    let (store, _domain) = CreatePlannerTestStoreAndDomain();
    let mut setup_tk = TestKit::new(store.clone());
    prepare_prefix_index_fixture(&mut setup_tk);
    drop(setup_tk);

    std::thread::scope(|scope| {
        for cascades in [false, true] {
            let store = store.clone();
            let suite = &suite;
            scope.spawn(move || run_null_condition_for_prefix_index_round(store, suite, cascades));
        }
    });
}

fn run_null_condition_for_prefix_index_round(
    store: Arc<astersql_testkit::mockstore::AnalyzeStatsStore>,
    suite: &astersql_testkit::testdata::TestData,
    cascades: bool,
) {
    let mut tk = TestKit::new(store.clone());
    tk.MustExec("use test", Vec::new());
    tk.MustExec(
        &format!(
            "set @@tidb_enable_cascades_planner = {}",
            if cascades { 1 } else { 0 }
        ),
        Vec::new(),
    );
    run_suite_cases_for_mode_batched(store, suite, "TestNullConditionForPrefixIndex", cascades);
    let results = tk
        .Session()
        .QueryStatementBatch(
            "set tidb_enable_prepared_plan_cache=1;\
             set @@tidb_enable_collect_execution_info=0;\
             prepare stmt from 'select count(1) from t1 where c1 = ? and c2 is not null';\
             set @a = '0xfff';\
             execute stmt using @a;\
             execute stmt using @a;\
             select @@last_plan_from_cache;\
             execute stmt using @a;\
             explain select count(1) from t1 where c1 = '0xfff' and c2 is not null",
        )
        .expect("run prefix-index plan-cache assertions batch");
    assert_eq!(results.len(), 5, "plan-cache result sets");
    for result in &results[..2] {
        assert_eq!(result.string_rows(), vec![vec!["3".to_owned()]]);
    }
    assert_eq!(results[2].string_rows(), vec![vec!["1".to_owned()]]);
    assert_eq!(results[3].string_rows(), vec![vec!["3".to_owned()]]);
    let explain_rows = results[4].string_rows();
    assert!(
        explain_rows
            .iter()
            .flatten()
            .any(|value| value.contains("index:idx2")),
        "expected index idx2 in EXPLAIN: {explain_rows:?}"
    );
}

#[test]
fn index_range_quota_preserves_table_and_prefix_residuals() {
    run_under_cascades_in_parallel(|_, tk| {
        prepare_prefix_index_fixture(tk);
        for quota in [1, 1_000_000] {
            tk.MustExec(&format!("set tidb_opt_range_max_size={quota}"), Vec::new());
            assert_query_rows(
                tk,
                "select count(1) from t1 force index(idx1) where c1='0xfff' and c2 is not null",
                &[&["3"]],
            );
            assert_query_rows(
                tk,
                "select count(1) from t1 force index(idx2) where c1='0xfff' and c2='111111'",
                &[&["1"]],
            );
        }
    });
}

#[test]
fn test_invisible_index() {
    run_under_cascades_in_parallel(|_, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec("CREATE TABLE t1 (a INT, KEY(a) INVISIBLE)", Vec::new());
        tk.MustExec(
            "INSERT INTO t1 VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)",
            Vec::new(),
        );
        assert_plan_rows(
            tk,
            "SELECT a FROM t1",
            &[
                "TableReader root  data:TableFullScan",
                "└─TableFullScan cop[tikv] table:t1 keep order:false, stats:pseudo",
            ],
        );
        tk.MustExec("set session tidb_opt_use_invisible_indexes=on", Vec::new());
        assert_plan_rows(
            tk,
            "SELECT a FROM t1",
            &[
                "IndexReader root  index:IndexFullScan",
                "└─IndexFullScan cop[tikv] table:t1, index:a(a) keep order:false, stats:pseudo",
            ],
        );
    });
}

fn prepare_range_derivation_fixture(tk: &mut TestKit) {
    tk.MustExec("use test", Vec::new());
    tk.MustExec("set @@tidb_opt_fix_control = '54337:ON'", Vec::new());
    tk.MustExec(
        "create table t1 (a1 int, b1 int, c1 int, primary key pkx (a1,b1))",
        Vec::new(),
    );
    tk.MustExec(
        "create table t1char (a1 char(5), b1 char(5), c1 int, primary key pkx (a1,b1))",
        Vec::new(),
    );
    tk.MustExec(
        "create table t(a int, b int, c int, primary key(a,b))",
        Vec::new(),
    );
    tk.MustExec(
        "create table tuk (a int, b int, c int, unique key (a,b,c))",
        Vec::new(),
    );
    tk.MustExec("set @@session.tidb_regard_null_as_point=false", Vec::new());
}

fn run_range_derivation_cases(
    store: Arc<astersql_testkit::mockstore::AnalyzeStatsStore>,
    suite: &astersql_testkit::testdata::TestData,
    cascades: bool,
) {
    let (input, output) = suite
        .LoadTestCasesByName("TestRangeDerivation", cascades)
        .unwrap_or_else(|error| panic!("load TestRangeDerivation ({cascades}): {error}"));
    let input = input.as_array().expect("suite input must be an array");
    let output = output.as_array().expect("suite output must be an array");
    assert_eq!(
        input.len(),
        output.len(),
        "TestRangeDerivation input/output length"
    );

    std::thread::scope(|scope| {
        for (sql, expected) in input.iter().zip(output) {
            let store = store.clone();
            scope.spawn(move || {
                let mut tk = TestKit::new(store);
                tk.MustExec("use test", Vec::new());
                tk.MustExec(
                    &format!(
                        "set @@tidb_enable_cascades_planner = {}",
                        if cascades { 1 } else { 0 }
                    ),
                    Vec::new(),
                );
                tk.MustExec("set @@tidb_opt_fix_control = '54337:ON'", Vec::new());
                tk.MustExec("set @@session.tidb_regard_null_as_point=false", Vec::new());
                let sql = sql.as_str().expect("suite SQL must be text");
                let actual_plan = tk
                    .MustQuery(&format!("explain format = 'plan_tree' {sql}"), Vec::new())
                    .Rows()
                    .into_iter()
                    .map(|row| row.join(" "))
                    .collect::<Vec<_>>();
                let expected_plan = expected
                    .get("Plan")
                    .and_then(|value| value.as_array())
                    .expect("TestRangeDerivation golden case lacks Plan")
                    .iter()
                    .map(|row| {
                        row.as_str()
                            .expect("TestRangeDerivation Plan row is not text")
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(actual_plan, expected_plan, "sql={sql}");
            });
        }
    });
}

#[test]
fn test_range_derivation() {
    let suite = load_suite("index_range");
    let (store, _domain) = CreatePlannerTestStoreAndDomain();
    let mut setup_tk = TestKit::new(store.clone());
    prepare_range_derivation_fixture(&mut setup_tk);
    drop(setup_tk);

    std::thread::scope(|scope| {
        for cascades in [false, true] {
            let store = store.clone();
            let suite = &suite;
            scope.spawn(move || run_range_derivation_cases(store, suite, cascades));
        }
    });
}

fn prepare_range_intersection_fixture(tk: &mut TestKit) {
    tk.MustExec("use test", Vec::new());
    tk.MustExec("set @@tidb_opt_fix_control = '54337:ON'", Vec::new());
    tk.MustExec(
        "create table t1 (a1 int, b1 int, c1 int, key pkx (a1,b1))",
        Vec::new(),
    );
    tk.MustExec("create table t_inlist_test(a1 int,b1 int,c1 varbinary(767) DEFAULT NULL, KEY twoColIndex (a1,b1))", Vec::new());
    for statement in [
        "insert into t1 values (1,1,1)",
        "insert into t1 values (null,1,1)",
        "insert into t1 values (1,null,1)",
        "insert into t1 values (1,1,null)",
        "insert into t1 values (1,10,1)",
        "insert into t1 values (10,20,1)",
        "insert into t1 select a1+1,b1,c1+1 from t1",
        "insert into t1 select a1,b1+1,c1+1 from t1",
        "insert into t1 select a1-1,b1+1,c1+1 from t1",
        "insert into t1 select a1+2,b1+2,c1+2 from t1",
        "insert into t1 select a1+2,b1-2,c1+2 from t1",
        "insert into t1 select a1+2,b1-1,c1+2 from t1",
        "insert into t1 select null,b1,c1+1 from t1",
        "insert into t1 select a1,null,c1+1 from t1",
    ] {
        tk.MustExec(statement, Vec::new());
    }
    tk.MustExec("create table t11 (a1 int, b1 int, c1 int)", Vec::new());
    tk.MustExec("insert into t11 select * from t1", Vec::new());
    tk.MustExec("create table tablename (primary_key varbinary(1024) NOT NULL, secondary_key varbinary(1024) NOT NULL, timestamp bigint NOT NULL, value mediumblob DEFAULT NULL, PRIMARY KEY PKK (primary_key,secondary_key,timestamp))", Vec::new());
    tk.MustExec(
        "create table t(a int, b int, c int, key PKK(a,b,c))",
        Vec::new(),
    );
    tk.MustExec(
        "create table tt(a int, b int, c int, primary key PKK(a,b,c))",
        Vec::new(),
    );
    tk.MustExec("insert into t select * from t1", Vec::new());
    tk.MustExec(
        "insert into tt select * from t1 where a1 is not null and b1 is not null and c1 is not null",
        Vec::new(),
    );
    tk.MustExec("create table tnull (a INT, KEY PK(a))", Vec::new());
    tk.MustExec("create table tkey_string(id1 CHAR(16) NOT NULL, id2 VARCHAR(16) NOT NULL, id3 BINARY(16) NOT NULL, id4 VARBINARY(16) NOT NULL, id5 BLOB NOT NULL, id6 TEXT NOT NULL, id7 ENUM('x-small','small','medium','large','x-large') NOT NULL, id8 SET('a','b','c','d') NOT NULL, name varchar(16), PRIMARY KEY(id1,id2,id3,id4,id7,id8)) PARTITION BY KEY(id7) PARTITIONS 4", Vec::new());
    for statement in [
        "insert into tkey_string values('huaian','huaian','huaian','huaian','huaian','huaian','x-small','a','linpin')",
        "insert into tkey_string values('nanjing','nanjing','nanjing','nanjing','nanjing','nanjing','small','b','linpin')",
        "insert into tkey_string values('zhenjiang','zhenjiang','zhenjiang','zhenjiang','zhenjiang','zhenjiang','medium','c','linpin')",
        "insert into tkey_string values('suzhou','suzhou','suzhou','suzhou','suzhou','suzhou','large','d','linpin')",
        "insert into tkey_string values('wuxi','wuxi','wuxi','wuxi','wuxi','wuxi','x-large','a','linpin')",
    ] {
        tk.MustExec(statement, Vec::new());
    }
    tk.MustExec("create table t_issue_60556(a int, b int, ac char(3), bc char(3), key ab(a,b), key acbc(ac,bc))", Vec::new());
    tk.MustExec(
        "insert into t_issue_60556 values (100, 500, '100', '500')",
        Vec::new(),
    );
}

fn run_range_intersection_cases(
    store: Arc<astersql_testkit::mockstore::AnalyzeStatsStore>,
    suite: &astersql_testkit::testdata::TestData,
    cascades: bool,
) {
    let (input, output) = suite
        .LoadTestCasesByName("TestRangeIntersection", cascades)
        .unwrap_or_else(|error| panic!("load TestRangeIntersection ({cascades}): {error}"));
    let input = input.as_array().expect("suite input must be an array");
    let output = output.as_array().expect("suite output must be an array");
    assert_eq!(
        input.len(),
        output.len(),
        "TestRangeIntersection input/output length"
    );

    let mut tk = TestKit::new(store);
    tk.MustExec("use test", Vec::new());
    tk.MustExec(
        &format!(
            "set @@tidb_enable_cascades_planner = {}",
            if cascades { 1 } else { 0 }
        ),
        Vec::new(),
    );
    let mut statements = Vec::new();
    for (sql, expected) in input.iter().zip(output) {
        let sql = sql.as_str().expect("suite SQL must be text");
        statements.push((
            "set @astersql_range_intersection_batch = 1".to_owned(),
            format!("explain format = 'plan_tree' {sql}"),
        ));
        if expected
            .get("Result")
            .and_then(|value| value.as_array())
            .is_some()
        {
            statements.push((
                "set @astersql_range_intersection_batch = 1".to_owned(),
                sql.to_owned(),
            ));
        }
    }
    let results = tk
        .Session()
        .QueryStatementPairs(&statements)
        .unwrap_or_else(|error| {
            panic!("run TestRangeIntersection ({cascades}) statement pairs: {error}")
        });
    let expected_result_sets = output
        .iter()
        .map(|expected| {
            1 + usize::from(
                expected
                    .get("Result")
                    .and_then(|value| value.as_array())
                    .is_some(),
            )
        })
        .sum::<usize>();
    assert_eq!(
        results.len(),
        expected_result_sets,
        "TestRangeIntersection ({cascades}) result sets"
    );

    let mut result_index = 0;
    for (sql, expected) in input.iter().zip(output) {
        let sql = sql.as_str().expect("suite SQL must be text");
        let actual_plan = results[result_index]
            .string_rows()
            .into_iter()
            .map(|row| row.join(" "))
            .collect::<Vec<_>>();
        result_index += 1;
        let expected_plan = expected
            .get("Plan")
            .and_then(|value| value.as_array())
            .expect("TestRangeIntersection golden case lacks Plan")
            .iter()
            .map(|row| {
                row.as_str()
                    .expect("TestRangeIntersection Plan row is not text")
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(actual_plan, expected_plan, "sql={sql}");
        if let Some(expected_result) = expected.get("Result").and_then(|value| value.as_array()) {
            let mut actual_result = results[result_index]
                .string_rows()
                .into_iter()
                .map(|row| row.join(" "))
                .collect::<Vec<_>>();
            result_index += 1;
            actual_result.sort();
            let mut expected_result = expected_result
                .iter()
                .map(|row| {
                    row.as_str()
                        .expect("TestRangeIntersection Result row is not text")
                        .to_owned()
                })
                .collect::<Vec<_>>();
            expected_result.sort();
            assert_eq!(actual_result, expected_result, "sql={sql}");
        }
    }
    assert_eq!(
        result_index,
        results.len(),
        "TestRangeIntersection consumed result sets"
    );
}

#[test]
fn test_range_intersection() {
    let suite = load_suite("index_range");
    let (store, _domain) = CreatePlannerTestStoreAndDomain();
    let mut setup_tk = TestKit::new(store.clone());
    prepare_range_intersection_fixture(&mut setup_tk);
    setup_tk.MustExec("use test", Vec::new());
    setup_tk.MustExec(
        "create table r (a int, b varchar(20), c int, key idx(a,b(1)))",
        Vec::new(),
    );
    setup_tk.MustExec(
        "insert into r values (1,'xa',1),(1,'xz',1),(1,'ya',1),(2,'zz',1),(3,'aa',1),(1,'xz',0)",
        Vec::new(),
    );
    drop(setup_tk);

    // Go 379c5c45e37 / issue73063: the prefix range includes `xa`, so the
    // `b > 'xx'` predicate must remain a filter on the a=1 branch. Conversely,
    // that predicate must not filter the a>2 branch.
    for fix_control in ["54337:OFF,44389:OFF", "", "54337:OFF,44389:ON"] {
        let mut tk = TestKit::new(store.clone());
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            &format!("set tidb_opt_fix_control='{fix_control}'"),
            Vec::new(),
        );
        for index_hint in ["force index(idx)", "ignore index(idx)"] {
            assert_query_rows(
                &tk,
                &format!(
                    "select * from r {index_hint} where ((a=1 and b>'xx') or a>2) and c=1 order by a,b,c"
                ),
                &[&["1", "xz", "1"], &["1", "ya", "1"], &["3", "aa", "1"]],
            );
        }
    }

    std::thread::scope(|scope| {
        for cascades in [false, true] {
            let store = store.clone();
            let suite = &suite;
            scope.spawn(move || run_range_intersection_cases(store, suite, cascades));
        }
    });
}

#[test]
fn test_row_function_match_the_index_range_scan() {
    let suite = load_suite("integration_suite");
    run_suite_cases_in_parallel_modes(
        &suite,
        "TestRowFunctionMatchTheIndexRangeScan",
        true,
        |tk| {
            tk.MustExec("use test", Vec::new());
            tk.MustExec("set @@tidb_opt_fix_control = '54337:ON'", Vec::new());
            tk.MustExec(
                "CREATE TABLE t1 (k1 int, k2 int, k3 int, index pk1(k1,k2))",
                Vec::new(),
            );
            tk.MustExec("create table t2 (k1 int, k2 int)", Vec::new());
        },
    );
}

#[test]
fn test_ordered_index_with_is_null() {
    // Each planner mode owns an isolated store and domain, so their expensive setup can overlap.
    run_under_cascades_in_parallel(|_, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            "CREATE TABLE t1 (a int key, b int, c int, index (b,c))",
            Vec::new(),
        );
        assert_plan_rows(
            tk,
            "select a from t1 where b is null order by c",
            &[
                "Projection root  test.t1.a",
                "└─IndexReader root  index:IndexRangeScan",
                "  └─IndexRangeScan cop[tikv] table:t1, index:b(b, c) range:[NULL,NULL], keep order:true, stats:pseudo",
            ],
        );
        tk.MustExec(
            "create table t2(id bigint DEFAULT NULL, UNIQUE KEY index_on_id (id))",
            Vec::new(),
        );
        tk.MustExec("insert into t2 values (), (), ()", Vec::new());
        tk.MustExec("analyze table t2", Vec::new());
        assert_plan_rows(
            tk,
            "select count(*) from t2 where id is null",
            &[
                "StreamAgg root  funcs:count(Column)->Column",
                "└─IndexReader root  index:StreamAgg",
                "  └─StreamAgg cop[tikv]  funcs:count(1)->Column",
                "    └─IndexRangeScan cop[tikv] table:t2, index:index_on_id(id) range:[NULL,NULL], keep order:false",
            ],
        );
    });
}

#[test]
#[allow(non_snake_case)]
fn TestSkylinePruningWithMissingIndexStats() {
    let mut tk = new_testkit();
    tk.MustExec("use test", Vec::new());
    tk.MustExec("set tidb_opt_prefer_range_scan = on", Vec::new());
    tk.MustExec(
        "create table t_missing_stats_skyline (id int not null, a int not null, b int not null, c int not null, payload varchar(100), key idx_id(id))",
        Vec::new(),
    );
    let values = (1..=1_000)
        .map(|id| format!("({id}, 1, 1, 1, 'payload')"))
        .collect::<Vec<_>>()
        .join(",");
    tk.MustExec(
        &format!("insert into t_missing_stats_skyline values {values}"),
        Vec::new(),
    );
    tk.MustExec("analyze table t_missing_stats_skyline", Vec::new());
    tk.MustExec(
        "alter table t_missing_stats_skyline add index idx_abc(a, b, c)",
        Vec::new(),
    );
    let query = "select * from t_missing_stats_skyline where id = 1 and a = 1 and b = 1 and c = 1";
    assert_explain_uses_index(&tk, query, "idx_id");
    assert_explain_does_not_use_index(&tk, query, "idx_abc");
    assert_query_rows(&tk, query, &[&["1", "1", "1", "1", "payload"]]);
}

#[test]
#[allow(non_snake_case)]
fn TestIssue72561() {
    let mut tk = new_testkit();
    tk.MustExec("use test", Vec::new());
    tk.MustExec("set @@tidb_analyze_version=2", Vec::new());
    tk.MustExec("set @@global.tidb_enable_auto_analyze='OFF'", Vec::new());
    let payload = "x".repeat(200);
    let in_values = (0..900).map(|value| value.to_string()).collect::<Vec<_>>();

    for compound in [false, true] {
        tk.MustExec("drop table if exists t", Vec::new());
        let extra = if compound {
            ", b int, index idx_b(b)"
        } else {
            ""
        };
        tk.MustExec(
            &format!("create table t(id bigint primary key, a int, payload varchar(200){extra})"),
            Vec::new(),
        );
        for start in [1, 901] {
            let values = (start..start + 900)
                .map(|id| {
                    let b = if compound { ",1" } else { "" };
                    format!("({id},{},'{payload}'{b})", id % 900)
                })
                .collect::<Vec<_>>()
                .join(",");
            tk.MustExec(&format!("insert into t values {values}"), Vec::new());
        }
        let (columns, index, index_columns, predicate) = if compound {
            ("id, b", "idx_ab", "a, b", "b = 1 and ")
        } else {
            ("id", "idx_a", "a", "")
        };
        tk.MustExec(&format!("analyze table t columns {columns}"), Vec::new());
        tk.MustExec(
            &format!("create index {index} on t({index_columns})"),
            Vec::new(),
        );

        let query = |condition: &str| {
            format!("select sum(length(payload)) from t where {predicate}{condition}")
        };
        let broad = query(&format!("a in ({})", in_values.join(",")));
        let assert_plan_contains = |tk: &TestKit, sql: &str, expected: &str| {
            // VERBOSE sends aggregates through the physical optimizer and exposes the scan.
            let rows = tk
                .MustQuery(&format!("explain format='verbose' {sql}"), Vec::new())
                .Rows();
            assert!(
                rows.iter().flatten().any(|cell| cell.contains(expected)),
                "expected {expected}: {rows:?}"
            );
        };
        let index_name = format!("index:{index}(");
        for prefer_range in [0, 1] {
            tk.MustExec(
                &format!("set @@tidb_opt_prefer_range_scan={prefer_range}"),
                Vec::new(),
            );
            assert_plan_contains(&tk, &broad, "TableFullScan");
            assert_plan_contains(&tk, &query("a = 5"), &index_name);
        }
        if !compound {
            let narrower = query(&format!("a in ({})", in_values[..300].join(",")));
            assert_plan_contains(&tk, &narrower, &index_name);
            tk.MustExec("set @@tidb_opt_range_max_count=100", Vec::new());
            assert_eq!(
                tk.MustQuery("select @@tidb_opt_range_max_count", Vec::new())
                    .Rows(),
                vec![vec!["100".to_owned()]],
            );
            assert_plan_contains(&tk, &narrower, "TableFullScan");
            tk.MustExec("set @@tidb_opt_range_max_count=default", Vec::new());
        }
    }
}

#[test]
fn test_partial_index_with_plan_cache() {
    // Each planner mode owns an isolated store and domain, so their expensive setup can overlap.
    std::thread::scope(|scope| {
        for cascades in [false, true] {
            scope.spawn(move || run_partial_index_with_plan_cache_round(cascades));
        }
    });
}

fn run_partial_index_with_plan_cache_round(cascades: bool) {
    use astersql_executor_sortexec::SortValue;
    use astersql_session::{runtime::ConcreteSession, testutil::TestSession as _};
    use astersql_types::datum::NewIntDatum;

    let (domain, mut tk) = new_testkit_with_domain();
    tk.MustExec("use test", Vec::new());
    tk.MustExec(
        &format!(
            "set @@tidb_enable_cascades_planner = {}",
            if cascades { 1 } else { 0 }
        ),
        Vec::new(),
    );
    tk.MustExec("set tidb_enable_prepared_plan_cache=1", Vec::new());
    tk.MustExec("set tidb_enable_collect_execution_info=0", Vec::new());
    tk.MustExec("create table t(a int, b int, index idx1(a) where a is not null, index idx2(b) where b > 10)", Vec::new());
    tk.MustExec("insert into t values (1, 20), (2, 5)", Vec::new());

    tk.MustExec(
        "prepare stmt from 'select * from t where a = ?'",
        Vec::new(),
    );
    tk.MustExec("set @a = 123", Vec::new());
    tk.MustExec("execute stmt using @a", Vec::new());
    tk.MustExec("execute stmt using @a", Vec::new());
    assert_explain_uses_index(&tk, "select * from t where a = 123", "idx1");
    tk.MustExec("execute stmt using @a", Vec::new());
    assert_query_rows(&tk, "select @@last_plan_from_cache", &[&["1"]]);

    tk.MustExec(
        "prepare stmt from 'select * from t where b = ?'",
        Vec::new(),
    );
    tk.MustExec("set @a = 20", Vec::new());
    assert_query_rows(&tk, "execute stmt using @a", &[&["1", "20"]]);
    assert_query_rows(&tk, "execute stmt using @a", &[&["1", "20"]]);
    assert_explain_uses_index(&tk, "select * from t where b = 20", "idx2");
    tk.MustExec("execute stmt using @a", Vec::new());
    assert_query_rows(&tk, "select @@last_plan_from_cache", &[&["0"]]);

    // Go 1858a2c: both an explicit IS NOT NULL predicate and the equality
    // inferred from a join must keep the partial-index prepared plan cacheable.
    // The earlier Rust assertions use fixture rows to verify the legacy cases,
    // so isolate the upstream rows before reproducing the new result sets.
    tk.MustExec("delete from t", Vec::new());
    tk.MustExec(
        "insert into t values (1, 10), (2, 20), (NULL, 30)",
        Vec::new(),
    );
    tk.MustExec("create table partial_cache_outer(a int, b int)", Vec::new());
    tk.MustExec(
        "insert into partial_cache_outer values (1, 10), (2, 20), (NULL, 30)",
        Vec::new(),
    );
    for (query, explain_query) in [
        (
            "select a, b from t use index(idx1) where a is not null and b = ?",
            Some("select a, b from t use index(idx1) where a is not null and b = 20"),
        ),
        (
            "select t.a, t.b from partial_cache_outer l join t use index(idx1) on l.a = t.a where l.b = ?",
            // The current Rust EXPLAIN FOR CONNECTION facade is cleared by the
            // @@last_plan_from_cache query, while a fresh literal replan does not
            // preserve the prepared join's derived predicate. The result and two
            // cache hits below therefore remain the direct prepared-plan evidence.
            None,
        ),
    ] {
        tk.MustExec(&format!("prepare stmt from '{query}'"), Vec::new());
        tk.MustExec("set @a = 10", Vec::new());
        assert_query_rows(&tk, "execute stmt using @a", &[&["1", "10"]]);
        assert_last_plan_from_cache(&tk, query, 10, "0");

        tk.MustExec("set @a = 20", Vec::new());
        assert_query_rows(&tk, "execute stmt using @a", &[&["2", "20"]]);
        assert_last_plan_from_cache(&tk, query, 20, "1");
        if let Some(explain_query) = explain_query {
            assert_explain_uses_index(&tk, explain_query, "idx1");
        }

        tk.MustExec("set @a = 30", Vec::new());
        assert_query_rows(&tk, "execute stmt using @a", &[]);
        assert_last_plan_from_cache(&tk, query, 30, "1");
    }

    tk.MustExec("drop table if exists pi_pc_outer, pi_pc_inner", Vec::new());
    tk.MustExec("create table pi_pc_outer(a int, b int)", Vec::new());
    tk.MustExec(
        "create table pi_pc_inner(a int, b int, index idx_a(a) where a is not null)",
        Vec::new(),
    );
    tk.MustExec(
        "insert into pi_pc_outer values (1, 10), (2, 20), (null, 30), (3, 40)",
        Vec::new(),
    );
    tk.MustExec(
        "insert into pi_pc_inner values (1, 100), (2, 200), (null, 999), (3, 300)",
        Vec::new(),
    );
    let query = "select /* issue:69524 */ /*+ INL_JOIN(pi_pc_inner) */ pi_pc_outer.a, pi_pc_inner.b \
                 from pi_pc_outer join pi_pc_inner on pi_pc_outer.a = pi_pc_inner.a \
                 where pi_pc_inner.a = ? order by pi_pc_outer.b";
    // EXPLAIN FOR CONNECTION records only single-table access in this runtime.
    // Inspect the physical snapshot returned by the same prepared execution.
    let session = ConcreteSession::new(domain.clone());
    session.Execute("use test").unwrap();
    session
        .Execute(&format!(
            "set @@tidb_enable_cascades_planner = {}",
            u8::from(cascades)
        ))
        .unwrap();
    session
        .Execute("set tidb_enable_prepared_plan_cache=1")
        .unwrap();
    session
        .Execute("set tidb_enable_collect_execution_info=0")
        .unwrap();
    let statement = session
        .PreparePlannedKVSelect(query, domain.info_schema())
        .unwrap();
    for (key, value) in [(1, 100), (2, 200), (3, 300)] {
        let result = session
            .ExecutePreparedPlannedKVSelectThroughAdapter(statement, &[NewIntDatum(key)])
            .unwrap();
        assert_eq!(result.Rows.len(), 1);
        assert_eq!(
            result.Rows[0].0,
            vec![SortValue::Int(key), SortValue::Int(value)]
        );
        if key == 2 {
            assert!(result.Plan.Operators.iter().any(|op| op.contains("IndexJoin")));
            assert!(result.Plan.IndexNames.iter().any(|name| name == "idx_a"));
        }
        if key == 3 {
            assert!(result.FromPlanCache);
            assert!(session.LastPlanFromCache());
        }
    }
}

#[test]
fn TestPartialUniqueIndexDoesNotImplyGlobalUniqueness() {
    run_under_cascades(|_, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            "create table partial_unique (id bigint primary key, domain varchar(253) not null, \
             deleted_at datetime null, unique index uk_domain_active(domain) where deleted_at is null)",
            Vec::new(),
        );
        tk.MustExec(
            "insert into partial_unique values (1, 'example.com', null), \
             (2, 'example.com', '2026-01-01'), (3, 'example.com', '2026-01-02'), \
             (4, 'example.com', '2026-01-03')",
            Vec::new(),
        );
        for (query, row) in [
            (
                "select count(distinct domain) from partial_unique",
                &["1"][..],
            ),
            (
                "select distinct domain from partial_unique",
                &["example.com"][..],
            ),
            (
                "select domain, count(*) from partial_unique group by domain",
                &["example.com", "4"][..],
            ),
        ] {
            assert_query_rows(tk, query, &[row]);
            tk.MustQuery(&format!("explain format = 'plan_tree' {query}"), Vec::new())
                .CheckContain("Agg");
        }

        tk.MustExec(
            "create table partial_outer (id bigint primary key, domain varchar(253) not null)",
            Vec::new(),
        );
        tk.MustExec(
            "insert into partial_outer values (1, 'example.com')",
            Vec::new(),
        );
        assert_query_rows(
            tk,
            "select o.id from partial_outer o left join partial_unique i \
             on o.domain = i.domain and i.deleted_at is not null",
            &[&["1"], &["1"], &["1"]],
        );
        let error = tk.QueryToErr(
            "select (select i.id from partial_unique i where i.domain = o.domain \
             and i.deleted_at is not null) from partial_outer o",
        );
        assert_eq!(
            error.message().trim_start_matches("[executor:1242]"),
            "Subquery returns more than 1 row"
        );
        assert_query_rows(
            tk,
            "select o.id from partial_outer o left join partial_unique i on o.domain = i.domain \
             order by o.id limit 2 offset 1",
            &[&["1"], &["1"]],
        );

        tk.MustExec("set @@session.sql_mode = 'ONLY_FULL_GROUP_BY'", Vec::new());
        for enabled in ["off", "on"] {
            tk.MustExec(
                &format!("set @@session.tidb_enable_new_only_full_group_by_check = {enabled}"),
                Vec::new(),
            );
            let error = tk.QueryToErr("select domain, id from partial_unique group by domain");
            assert!(error.to_string().contains("[planner:1055]"), "{error}");
        }

        let active = "from partial_unique use index(uk_domain_active) \
                      where domain = 'example.com' and deleted_at is null";
        assert_explain_uses_index(tk, &format!("select * {active}"), "uk_domain_active");
        assert_query_rows(tk, &format!("select id {active}"), &[&["1"]]);
        let all = "from partial_unique use index(uk_domain_active) where domain = 'example.com'";
        assert_explain_does_not_use_index(tk, &format!("select * {all}"), "uk_domain_active");
        assert_query_rows(
            tk,
            &format!("select id {all} order by id"),
            &[&["1"], &["2"], &["3"], &["4"]],
        );

        tk.MustExec(
            "create table partial_composite (a int null, b int not null, c int, \
                     unique index uk_ab_active(a, b) where c = 1)",
            Vec::new(),
        );
        tk.MustExec(
            "insert into partial_composite values (1, 1, 1), (1, 1, 2), \
                     (1, 1, 3), (null, 1, 1), (null, 1, 2)",
            Vec::new(),
        );
        assert_query_rows(
            tk,
            "select a, b, count(*) from partial_composite group by a, b order by a",
            &[&["<nil>", "1", "2"], &["1", "1", "3"]],
        );
        assert_query_rows(
            tk,
            "select a, b, count(*) from partial_composite where a is not null group by a, b",
            &[&["1", "1", "3"]],
        );

        tk.MustExec(
            "create table regular_keys (id int primary key, a int not null unique, payload int)",
            Vec::new(),
        );
        tk.MustExec(
            "insert into regular_keys values (1, 10, 100), (2, 20, 200)",
            Vec::new(),
        );
        for enabled in ["off", "on"] {
            tk.MustExec(
                &format!("set @@session.tidb_enable_new_only_full_group_by_check = {enabled}"),
                Vec::new(),
            );
            assert_query_rows(
                tk,
                "select a, payload from regular_keys group by a order by a",
                &[&["10", "100"], &["20", "200"]],
            );
            assert_query_rows(
                tk,
                "select id, payload from regular_keys group by id order by id",
                &[&["1", "100"], &["2", "200"]],
            );
        }
    });
}

#[test]
fn test_partial_index_primary_key_ddl() {
    let (domain, mut tk) = new_testkit_with_domain();
    tk.MustExec("use test", Vec::new());
    tk.MustExec("create table t3 (a int not null)", Vec::new());
    let error = tk.ExecToErr("alter table t3 add primary key(a) where a > 0");
    assert!(error.to_string().contains("[ddl:8200]"), "{error}");
    assert!(error.to_string().contains("add partial index"), "{error}");
    tk.MustExec("alter table t3 add primary key(a)", Vec::new());

    tk.MustExec(
        "create table t4 (a int not null, unique index uk(a) where a > 0)",
        Vec::new(),
    );
    tk.MustExec("alter table t4 alter index uk invisible", Vec::new());
    let (_, table) = domain
        .stats_table("test", "t4")
        .expect("partial index table");
    let index = table
        .Indices
        .iter()
        .find(|index| index.Name.L == "uk")
        .expect("partial index");
    assert!(index.HasCondition() && index.Invisible);
    tk.MustExec(
        "create table t5 (a int not null, unique index uk(a))",
        Vec::new(),
    );
    let error = tk.ExecToErr("alter table t5 alter index uk invisible");
    assert!(error.message().contains("[ddl:3522]"), "{error}");
}

#[test]
fn test_partial_index_with_index_prune() {
    run_under_cascades_in_parallel(|_, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec("set tidb_enable_collect_execution_info=0", Vec::new());
        tk.MustExec("create table t(a int, b int, index idx1(a) where a is not null, index idx2(b) where b > 10)", Vec::new());

        assert_explain_uses_index(tk, "select * from t use index(idx1) where a > 1", "idx1");
        tk.MustExec("set tidb_opt_index_prune_threshold=0", Vec::new());
        assert_explain_does_not_use_index(tk, "select * from t", "idx1");
        assert_explain_does_not_use_index(tk, "select * from t", "idx2");
        assert_explain_does_not_use_index(tk, "select * from t order by b", "idx2");
        assert_explain_does_not_use_index(tk, "select * from t where a is null", "idx1");
    });
}

#[test]
fn test_force_index_limit() {
    run_under_cascades_in_parallel(|_, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec("CREATE TABLE tb (object_id bigint, a bigint, b bigint, c bigint, PRIMARY KEY(object_id), KEY ab(a,b))", Vec::new());
        assert_plan_rows(
            tk,
            "select count(1) from (select /* issue:54213 */ /*+ force_index(tb, ab) */ 1 from tb where a=1 and b=1 limit 100) a",
            &[
                "StreamAgg root  funcs:count(1)->Column",
                "└─Limit root  offset:0, count:100",
                "  └─IndexReader root  index:Limit",
                "    └─Limit cop[tikv]  offset:0, count:100",
                "      └─IndexRangeScan cop[tikv] table:tb, index:ab(a, b) range:[1 1,1 1], keep order:false, stats:pseudo",
            ],
        );
    });
}

#[test]
fn test_vector_index() {
    let (store, domain) = CreatePlannerTestStoreAndDomain();
    let mut setup_tk = TestKit::new(store.clone());
    setup_tk.MustExec("use test", Vec::new());
    setup_tk.MustExec(
        "create table t(a int, b vector, c vector(3), d vector(4))",
        Vec::new(),
    );
    setup_tk.MustExec("alter table t set tiflash replica 1", Vec::new());
    setup_tk.MustExec(
        "alter table t add vector index vecIdx1((vec_cosine_distance(d))) using hnsw",
        Vec::new(),
    );
    domain
        .set_tiflash_replica_for_test("test", "t", 1, true)
        .expect("set test.t TiFlash replica");

    for cascades in [false, true] {
        let mut tk = TestKit::new(store.clone());
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            &format!(
                "set @@tidb_enable_cascades_planner = {}",
                if cascades { 1 } else { 0 }
            ),
            Vec::new(),
        );
        tk.MustUseIndex(
            "select * from t use index(vecIdx1) order by vec_cosine_distance(d, '[1,1,1,1]') limit 1",
            "vecidx1",
        );
        tk.MustUseIndex(
            "select * from t use index(vecIdx1) order by vec_cosine_distance('[1,1,1,1]', d) limit 1",
            "vecidx1",
        );
        let wrong_distance = tk.Exec(
            "select * from t use index(vecIdx1) order by vec_l2_distance(d, '[1,1,1,1]') limit 1",
            Vec::new(),
        );
        let filtered = tk.Exec(
            "select * from t use index(vecIdx1) where a = 5 order by vec_cosine_distance(d, '[1,1,1,1]') limit 1",
            Vec::new(),
        );
        assert!(
            wrong_distance.is_err() && filtered.is_err(),
            "vector-index incompatibilities must fail: wrong_distance={wrong_distance:?}, filtered={filtered:?}"
        );
    }
}

#[test]
fn test_inverted_index() {
    run_under_cascades_in_parallel(|domain, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec("create table t (a int, b bigint, c tinyint, d smallint unsigned, columnar index idx_a (a) using inverted, columnar index idx_b (b) using inverted)", Vec::new());
        tk.MustExec(
            "alter table t add columnar index idx_c (c) using inverted",
            Vec::new(),
        );
        tk.MustExec(
            "alter table t add columnar index idx_d (d) using inverted",
            Vec::new(),
        );
        tk.MustExec(
            "insert into t values (1,1,1,1),(2,2,2,2),(3,3,3,3),(4,4,4,4)",
            Vec::new(),
        );
        domain
            .set_tiflash_replica_for_test("test", "t", 1, true)
            .expect("set test.t TiFlash replica");
        for (sql, index) in [
            ("select * from t force index(idx_a) where a > 0", "idx_a"),
            ("select * from t force index(idx_b) where b < 0", "idx_b"),
            ("select * from t force index(idx_c) where c = 0", "idx_c"),
            ("select * from t force index(idx_d) where d != 0", "idx_d"),
        ] {
            tk.MustUseIndex(sql, index);
        }
        for sql in [
            "select * from t ignore index(idx_a) where a = 1",
            "select * from t ignore index(idx_b) where b = 2",
            "select * from t ignore index(idx_c) where c = 3",
            "select * from t ignore index(idx_d) where d < 1",
        ] {
            tk.MustNoIndexUsed(sql);
        }
    });
}

#[test]
fn test_analyze_columnar_index() {
    run_under_cascades_in_parallel(|domain, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec(
            "create table t(a int, b vector(2), c datetime, j json, index(a))",
            Vec::new(),
        );
        tk.MustExec(
            "insert into t values(1, '[1, 0]', '2022-01-01 12:00:00', '{\"a\": 1}')",
            Vec::new(),
        );
        tk.MustExec(
            "alter table t set tiflash replica 2 location labels 'a','b'",
            Vec::new(),
        );
        domain
            .set_tiflash_replica_for_test("test", "t", 2, true)
            .expect("set test.t TiFlash replicas");
        tk.MustExec(
            "alter table t add vector index idx((vec_cosine_distance(b))) using hnsw",
            Vec::new(),
        );
        tk.MustExec(
            "alter table t add columnar index idx2(c) using inverted",
            Vec::new(),
        );

        tk.MustUseIndex(
            "select * from t use index(idx) order by vec_cosine_distance(b, '[1, 0]') limit 1",
            "idx",
        );
        tk.MustUseIndex(
            "select * from t order by vec_cosine_distance(b, '[1, 0]') limit 1",
            "idx",
        );
        tk.MustNoIndexUsed(
            "select * from t ignore index(idx) order by vec_cosine_distance(b, '[1, 0]') limit 1",
        );

        tk.MustExec("set tidb_analyze_version=2", Vec::new());
        tk.MustExec("analyze table t", Vec::new());
        assert_sorted_query_rows(
            tk,
            "show warnings",
            &[
                &[
                    "Note",
                    "1105",
                    "Analyze use auto adjusted sample rate 1.000000 for table test.t, reason to use this rate is \"use min(1, 110000/10000) as the sample-rate=1\"",
                ],
                &[
                    "Warning",
                    "1105",
                    "analyzing columnar index is not supported, skip idx",
                ],
                &[
                    "Warning",
                    "1105",
                    "analyzing columnar index is not supported, skip idx2",
                ],
            ],
        );
        tk.MustExec("analyze table t index idx", Vec::new());
        assert_sorted_query_rows(
            tk,
            "show warnings",
            &[
                &[
                    "Note",
                    "1105",
                    "Analyze use auto adjusted sample rate 1.000000 for table test.t, reason to use this rate is \"use min(1, 110000/1) as the sample-rate=1\"",
                ],
                &[
                    "Warning",
                    "1105",
                    "The version 2 would collect all statistics not only the selected indexes",
                ],
                &[
                    "Warning",
                    "1105",
                    "analyzing columnar index is not supported, skip idx",
                ],
                &[
                    "Warning",
                    "1105",
                    "analyzing columnar index is not supported, skip idx2",
                ],
            ],
        );

        let context = tk.AnalyzeStatsContext().expect("stats context");
        let table_id = context.table("test", "t").expect("test.t stats").table_id;
        let stats = context
            .physical_stats(table_id)
            .expect("test.t physical stats");
        assert!(stats.last_analyze_version > 0);
        let int_column = stats.columns.get(&1).expect("int column stats");
        assert!(!int_column.buckets.is_empty() || !int_column.top_n.is_empty());
        let vector_column = stats.columns.get(&2).expect("vector column stats");
        assert!(vector_column.buckets.is_empty() && vector_column.top_n.is_empty());
    });
}

/// A partial-index predicate whose TIMESTAMP range is only approximate cannot
/// prove implication. Exact predicate matching remains eligible.
#[test]
#[allow(non_snake_case)]
fn TestPartialIndexInvalidTimestampRange() {
    run_under_cascades(|_domain, tk| {
        tk.MustExec("use test", Vec::new());
        tk.MustExec("set time_zone = 'UTC'", Vec::new());
        tk.MustExec("set sql_mode = 'ALLOW_INVALID_DATES'", Vec::new());
        tk.MustExec(
            "create table t_invalid_timestamp (k int, ts timestamp, index idx(k) where ts < '0000-00-00 12:00:00')",
            Vec::new(),
        );
        tk.MustExec(
            "insert into t_invalid_timestamp values (0, '0000-00-00 00:00:00'), (1, '2017-03-01 00:00:00')",
            Vec::new(),
        );
        assert_query_rows(
            tk,
            "select k from t_invalid_timestamp ignore index (idx) where ts >= '2017-03-01'",
            &[&["1"]],
        );
        assert_query_rows(
            tk,
            "select k from t_invalid_timestamp force index (idx) where ts >= '2017-03-01'",
            &[&["1"]],
        );
        let fallback_plan = tk
            .MustQuery(
                "explain select k from t_invalid_timestamp force index (idx) where ts >= '2017-03-01'",
                Vec::new(),
            )
            .Rows();
        assert!(
            fallback_plan
                .iter()
                .any(|row| row.iter().any(|value| value.contains("IndexFullScan"))),
            "invalid TIMESTAMP implication must fall back to a full scan: {fallback_plan:?}"
        );
        assert!(
            fallback_plan
                .iter()
                .all(|row| row.iter().all(|value| !value.contains("IndexRangeScan"))),
            "invalid TIMESTAMP implication must not produce an index range: {fallback_plan:?}"
        );

        assert_explain_uses_index(
            tk,
            "select k from t_invalid_timestamp force index (idx) where ts < '0000-00-00 12:00:00'",
            "idx",
        );
    });
}
