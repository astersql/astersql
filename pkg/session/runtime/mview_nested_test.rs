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

use super::{ConcreteSession, Fixture, query, reject, setup};

fn nested() -> (Fixture, ConcreteSession) {
    setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10),(2,20)",
        "create materialized view log on t(a,b)",
        "create materialized view mv_parent(a,s,cnt) refresh fast as select a,sum(b),count(1) from t group by a",
        "create materialized view log on mv_parent(a,s,cnt)",
        "create materialized view mv_child(a,cnt) refresh fast as select a,count(1) from mv_parent group by a",
    ])
}

#[test]
fn nested_create_requires_tracked_columns() {
    let (_f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10),(1,5),(2,7)",
        "create materialized view log on t(a,b)",
        "create materialized view mv_parent(a,cnt,total) as select a,count(1),sum(b) from t group by a",
    ]);
    let create = "create materialized view mv_child(a,parent_cnt,child_cnt) as select a,sum(cnt),count(1) from mv_parent group by a";
    reject(
        &s,
        create,
        "materialized view log does not exist for source object test.mv_parent",
    );
    query(&s, "create materialized view log on mv_parent(a)");
    reject(
        &s,
        create,
        "materialized view log does not contain column cnt",
    );
    query(&s, "drop materialized view log on mv_parent");
    query(&s, "create materialized view log on mv_parent(a,cnt)");
    query(&s, create);
    assert_eq!(
        query(&s, "select * from mv_child order by a"),
        vec![vec!["1", "2", "1"], vec!["2", "1", "1"]]
    );
}

#[test]
fn nested_dependency_chain_and_source_lifecycle() {
    let (f, s) = nested();
    let table = |name: &str| f.domain.table_by_name("test", name).unwrap();
    let parent = table("mv_parent");
    let child = table("mv_child");
    let log = table("$mlog$mv_parent");
    assert_eq!(
        child.MaterializedView.as_ref().unwrap().BaseTableIDs,
        [parent.ID]
    );
    let links = parent.MaterializedViewBase.as_ref().unwrap();
    assert_eq!(links.MLogID, log.ID);
    assert_eq!(links.MViewIDs, [child.ID]);
    let meta = log.MaterializedViewLog.as_ref().unwrap();
    assert_eq!(meta.BaseTableID, parent.ID);
    assert_eq!(meta.DependentMViewIDs, [child.ID]);
    let sources = || {
        query(
            &s,
            "select MVIEW_ID,MLOG_ID from mysql.tidb_mview_fast_refresh_source_info order by MVIEW_ID",
        )
    };
    let input = vec![parent.ID.to_string(), table("$mlog$t").ID.to_string()];
    assert_eq!(
        sources(),
        vec![
            input.clone(),
            vec![child.ID.to_string(), log.ID.to_string()]
        ]
    );
    query(&s, "create materialized view log on mv_child(a,cnt)");
    query(
        &s,
        "create materialized view mv_leaf(a,cnt) as select a,count(1) from mv_child group by a",
    );
    for name in ["mv_parent", "mv_child"] {
        reject(
            &s,
            &format!("drop materialized view {name}"),
            "DROP MATERIALIZED VIEW with materialized view dependencies",
        );
        reject(
            &s,
            &format!("drop materialized view log on {name}"),
            "dependent materialized views exist",
        );
    }
    assert!(query(&s, "show tables like '__mv_shadow_%'").is_empty());
    query(&s, "drop materialized view mv_leaf");
    query(&s, "drop materialized view log on mv_child");
    query(&s, "drop materialized view mv_child");
    let parent = table("mv_parent");
    let links = parent.MaterializedViewBase.as_ref().unwrap();
    assert!(links.MViewIDs.is_empty());
    assert_eq!(links.MLogID, log.ID);
    assert!(
        table("$mlog$mv_parent")
            .MaterializedViewLog
            .as_ref()
            .unwrap()
            .DependentMViewIDs
            .is_empty()
    );
    assert_eq!(sources(), vec![input.clone()]);
    query(&s, "drop materialized view log on mv_parent");
    assert_eq!(sources(), vec![input]);
    query(&s, "drop materialized view mv_parent");
    assert!(sources().is_empty());
}

#[test]
fn nested_fast_refresh() {
    for method in ["fast", "complete delta apply"] {
        let (_f, s) = setup(&[
            "create table t(a int not null,b int not null,v int)",
            "insert into t values(1,1,10),(1,1,5),(1,2,7),(2,1,4)",
            "create materialized view log on t(a,b,v)",
            "create materialized view mv_parent(a,b,s,cnt,cnt_v) refresh fast as select a,b,sum(v),count(1),count(v) from t group by a,b",
            "create materialized view log on mv_parent(a,b,s,cnt)",
            "create materialized view mv_child(a,s,cnt,cnt_s) refresh fast as select a,sum(s),count(1),count(s) from mv_parent group by a",
        ]);
        let child = || query(&s, "select * from mv_child order by a");
        let refresh = || {
            query(&s, &format!("refresh materialized view mv_parent {method}"));
            query(&s, "refresh materialized view mv_child fast");
        };
        let initial = child();
        assert_eq!(
            initial,
            vec![vec!["1", "22", "2", "2"], vec!["2", "4", "1", "1"]]
        );
        query(&s, "update t set v=11 where a=1 and b=1 and v=10");
        query(&s, "delete from t where a=1 and b=2");
        query(&s, "insert into t values(3,1,8)");
        query(&s, "refresh materialized view mv_child fast");
        assert_eq!(child(), initial);
        refresh();
        assert_eq!(
            child(),
            vec![
                vec!["1", "16", "1", "1"],
                vec!["2", "4", "1", "1"],
                vec!["3", "8", "1", "1"]
            ]
        );
        query(&s, "update t set a=1,b=3,v=null where a=3 and b=1");
        query(&s, "update t set v=null where a=1 and b=1");
        refresh();
        assert_eq!(
            query(&s, "select * from mv_parent order by a,b"),
            vec![
                vec!["1", "1", "<nil>", "2", "0"],
                vec!["1", "3", "<nil>", "1", "0"],
                vec!["2", "1", "4", "1", "1"]
            ]
        );
        assert_eq!(
            child(),
            vec![vec!["1", "<nil>", "2", "0"], vec!["2", "4", "1", "1"]]
        );
        query(&s, "update t set v=9 where a=1 and b=3");
        refresh();
        assert_eq!(
            child(),
            vec![vec!["1", "9", "2", "1"], vec!["2", "4", "1", "1"]]
        );
    }
}

#[test]
fn nested_fast_refresh_min_max() {
    let (_f, s) = setup(&[
        "create table t(a int not null,b int not null,v int not null,key idx_ab(a,b))",
        "insert into t values(1,1,10),(1,1,30),(1,2,5),(2,1,8)",
        "create materialized view log on t(a,b,v)",
        "create materialized view mv_parent(a,b,cnt,mx,mn) refresh fast as select a,b,count(1),max(v),min(v) from t group by a,b",
        "create materialized view log on mv_parent(a,b,cnt,mx,mn)",
        "create materialized view mv_child(a,cnt,mx,mn) refresh fast as select a,count(1),max(mx),min(mn) from mv_parent group by a",
    ]);
    let child = || query(&s, "select * from mv_child order by a");
    assert_eq!(
        child(),
        vec![vec!["1", "2", "30", "5"], vec!["2", "1", "8", "8"]]
    );
    query(&s, "delete from t where a=1 and b=1 and v=30");
    query(&s, "refresh materialized view mv_parent fast");
    query(&s, "refresh materialized view mv_child fast");
    assert_eq!(
        child(),
        vec![vec!["1", "2", "10", "5"], vec!["2", "1", "8", "8"]]
    );
}

#[test]
fn nested_purge_preserves_deltas_for_slowest_checkpoint() {
    for multiple in [false, true] {
        let (f, s) = setup(&[
            "create table t(a int not null,b int not null,v int not null)",
            "insert into t values(1,1,10),(2,1,20)",
            "create materialized view log on t(a,b,v)",
            "create materialized view mv_parent(a,b,s,cnt) as select a,b,sum(v),count(1) from t group by a,b",
            "create materialized view log on mv_parent(a,b,s,cnt)",
        ]);
        for name in ["mv_one", "mv_two"]
            .into_iter()
            .take(if multiple { 2 } else { 1 })
        {
            query(
                &s,
                &format!(
                    "create materialized view {name}(a,s,cnt,cnt_s) as select a,sum(s),count(1),count(s) from mv_parent group by a"
                ),
            );
        }
        let id = |name: &str| f.domain.table_by_name("test", name).unwrap().ID;
        let checkpoint = |name: &str| {
            query(&s,&format!("select LAST_SUCCESS_READ_TSO from mysql.tidb_mview_refresh_info where MVIEW_ID={}",id(name)))[0][0].parse::<u64>().unwrap()
        };
        let purge = |expected: u64| {
            query(&s, "purge materialized view log on mv_parent");
            assert_eq!(
                query(
                    &s,
                    &format!(
                        "select LAST_PURGED_TSO from mysql.tidb_mlog_purge_info where MLOG_ID={}",
                        id("$mlog$mv_parent")
                    )
                ),
                vec![vec![expected.to_string()]]
            );
            query(&s, "select a,b,s,cnt from `$mlog$mv_parent` order by a,b")
        };
        let first = checkpoint("mv_one");
        assert!(first > 0);
        query(&s, "insert into t values(1,2,7)");
        query(&s, "refresh materialized view mv_parent fast");
        if !multiple {
            assert_eq!(purge(first), vec![vec!["1", "2", "7", "1"]]);
            query(&s, "refresh materialized view mv_one fast");
            assert_eq!(
                query(&s, "select * from mv_one order by a"),
                vec![vec!["1", "17", "2", "2"], vec!["2", "20", "1", "1"]]
            );
            continue;
        }
        query(&s, "refresh materialized view mv_two fast");
        let second = checkpoint("mv_two");
        assert!(second > first);
        query(&s, "insert into t values(3,1,8)");
        query(&s, "refresh materialized view mv_parent fast");
        assert_eq!(
            purge(first),
            vec![vec!["1", "2", "7", "1"], vec!["3", "1", "8", "1"]]
        );
        query(&s, "refresh materialized view mv_one fast");
        let third = checkpoint("mv_one");
        assert!(third > second);
        assert_eq!(purge(second), vec![vec!["3", "1", "8", "1"]]);
        query(&s, "refresh materialized view mv_two fast");
        assert!(checkpoint("mv_two") > third);
        for name in ["mv_one", "mv_two"] {
            assert_eq!(
                query(&s, &format!("select * from {name} order by a")),
                vec![
                    vec!["1", "17", "2", "2"],
                    vec!["2", "20", "1", "1"],
                    vec!["3", "8", "1", "1"]
                ]
            );
        }
        assert!(purge(third).is_empty());
    }
}

#[test]
fn nested_source_recovery_atomicity() {
    let (f, s) = nested();
    query(
        &s,
        "create materialized view mv_peer(a,s,cnt) as select a,sum(b),count(1) from t group by a",
    );
    let id = |name: &str| f.domain.table_by_name("test", name).unwrap().ID;
    let corrupt = |name: &str| {
        query(
            &s,
            &format!(
                "update mysql.tidb_mview_fast_refresh_source_info set MLOG_ID=-1 where MVIEW_ID={}",
                id(name)
            ),
        );
    };
    let info = || {
        query(
            &s,
            "select * from mysql.tidb_mview_refresh_info order by MVIEW_ID",
        )
    };
    let sources = || {
        query(
            &s,
            "select * from mysql.tidb_mview_fast_refresh_source_info order by MVIEW_ID,MLOG_ID",
        )
    };
    let watermark = |name: &str| {
        query(
            &s,
            &format!(
                "select LAST_SUCCESS_READ_TSO from mysql.tidb_mview_refresh_info where MVIEW_ID={}",
                id(name)
            ),
        )
    };
    corrupt("mv_parent");
    let before = (info(), sources());
    query(&s, "insert into t values(1,5),(3,7)");
    for point in [
        "mockRefreshMaterializedViewErrorAfterDataChanges",
        "mockRefreshMaterializedViewAfterReplaceSourceInfoError",
    ] {
        let _guard = astersql_testkit_testfailpoint::enable(
            &format!("github.com/pingcap/tidb/pkg/executor/{point}"),
            "return(\"source recovery rollback\")",
        );
        reject(
            &s,
            "refresh materialized view mv_parent complete delta apply",
            "source recovery rollback",
        );
        assert_eq!((info(), sources()), before);
        assert_eq!(
            query(&s, "select * from mv_parent order by a"),
            vec![vec!["1", "10", "1"], vec!["2", "20", "1"]]
        );
        assert!(query(&s, "select * from `$mlog$mv_parent`").is_empty());
    }
    let peer = watermark("mv_peer");
    query(
        &s,
        "refresh materialized view mv_parent complete delta apply",
    );
    assert_eq!(watermark("mv_peer"), peer);
    query(&s, "refresh materialized view mv_child fast");
    let child = || query(&s, "select * from mv_child order by a");
    assert_eq!(
        child(),
        vec![vec!["1", "1"], vec!["2", "1"], vec!["3", "1"]]
    );
    corrupt("mv_child");
    query(&s, "insert into t values(4,11)");
    query(&s, "refresh materialized view mv_parent fast");
    let old = (child(), watermark("mv_child"));
    reject(
        &s,
        "refresh materialized view mv_child fast",
        "[executor:8183]refresh materialized view test.mv_child fast:",
    );
    assert_eq!((child(), watermark("mv_child")), old);
    query(
        &s,
        "refresh materialized view mv_child complete delta apply",
    );
    assert_eq!(
        query(
            &s,
            &format!(
                "select MLOG_ID from mysql.tidb_mview_fast_refresh_source_info where MVIEW_ID={}",
                id("mv_child")
            )
        ),
        vec![vec![id("$mlog$mv_parent").to_string()]]
    );
    assert_eq!(
        child(),
        vec![
            vec!["1", "1"],
            vec!["2", "1"],
            vec!["3", "1"],
            vec!["4", "1"]
        ]
    );
    query(&s, "insert into t values(5,13)");
    query(&s, "refresh materialized view mv_parent fast");
    query(&s, "refresh materialized view mv_child fast");
    assert_eq!(
        child(),
        vec![
            vec!["1", "1"],
            vec!["2", "1"],
            vec!["3", "1"],
            vec!["4", "1"],
            vec!["5", "1"]
        ]
    );
}

#[test]
fn nested_dry_run_uses_internal_schema() {
    let (_f, s) = nested();
    query(&s, "insert into t values(1,5)");
    let checkpoint = || {
        query(
            &s,
            "select LAST_SUCCESS_READ_TSO from mysql.tidb_mview_refresh_info order by MVIEW_ID",
        )
    };
    let original = checkpoint();
    for (mode, operator) in [
        ("complete delta apply", "MViewCompleteDeltaApply"),
        ("fast", "MViewDeltaMerge"),
    ] {
        for _ in 0..2 {
            let rows = query(
                &s,
                &format!("refresh materialized view mv_parent {mode} dry run"),
            );
            assert!(
                rows.iter().flatten().any(|value| value.contains(operator)),
                "{rows:?}"
            );
            assert_eq!(
                query(&s, "select * from mv_parent order by a"),
                vec![vec!["1", "10", "1"], vec!["2", "20", "1"]]
            );
            assert_eq!(checkpoint(), original);
            assert_eq!(
                query(&s, "select count(*) from mysql.tidb_mview_refresh_hist"),
                vec![vec!["0"]]
            );
        }
    }
    query(
        &s,
        "refresh materialized view mv_parent complete delta apply",
    );
    assert_eq!(
        query(&s, "select * from mv_parent order by a"),
        vec![vec!["1", "15", "2"], vec!["2", "20", "1"]]
    );
}

#[test]
fn nested_modify_column_follows_aliases_and_skips_unreferenced_output() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10)",
        "create materialized view log on t(a,b)",
        "create materialized view mv1(k,l,cnt) as select a,b,count(1) from t group by a,b",
        "create materialized view log on mv1(k,l,cnt)",
        "create materialized view mv2(x,y,cnt) as select k,l,count(1) from mv1 group by k,l",
        "create materialized view sibling(q,r,cnt) as select k,l,count(1) from mv1 group by k,l",
        "create materialized view log on mv2(x,y)",
        "create materialized view mv3(i,j,cnt) as select x,y,count(1) from mv2 group by x,y",
        "create materialized view log on mv3(i,j)",
        "create materialized view unaffected(c,n) as select cnt,count(1) from mv1 where cnt>0 group by cnt",
        "create materialized view log on unaffected(c)",
        "create materialized view unaffected_nested(z,n) as select c,count(1) from unaffected where c>0 group by c",
    ]);
    let unaffected = || query(&s, "select * from unaffected_nested order by z");
    let before = unaffected();
    query(
        &s,
        "alter table t modify column a bigint not null, modify column b bigint not null",
    );
    for name in [
        "t",
        "$mlog$t",
        "mv1",
        "$mlog$mv1",
        "mv2",
        "sibling",
        "$mlog$mv2",
        "mv3",
        "$mlog$mv3",
    ] {
        let table = f.domain.table_by_name("test", name).unwrap();
        for c in &table.Columns[..2] {
            assert_eq!(
                c.GetType(),
                astersql_parser_mysql::r#type::TypeLonglong,
                "{name}"
            )
        }
    }
    assert_eq!(unaffected(), before);
    query(&s, "insert into t values(2147483648,2147483649)");
    for name in ["mv1", "mv2", "mv3"] {
        query(&s, &format!("refresh materialized view {name} fast"));
    }
    assert_eq!(
        query(&s, "select * from mv3 order by i"),
        vec![vec!["1", "10", "1"], vec!["2147483648", "2147483649", "1"]]
    );
}

#[test]
fn nested_modify_column_rechecks_downstream_usage_after_precheck() {
    use astersql_meta_model::group_3::{ACTION_MODIFY_COLUMN, Job};
    for (sql, reason) in [
        (
            "create materialized view blocker(l,cnt) as select l,count(1) from mv1 where k>0 group by l",
            "WHERE clause",
        ),
        (
            "create materialized view blocker(l,s,cnt) as select l,sum(k),count(1) from mv1 group by l",
            "non-direct SELECT expressions",
        ),
    ] {
        let (f, s) = setup(&[
            "create table t(a int not null,b int not null)",
            "create materialized view log on t(a,b)",
            "create materialized view mv1(k,l,cnt) as select a,b,count(1) from t group by a,b",
            "create materialized view log on mv1(k,l)",
        ]);
        let base = f.domain.table_by_name("test", "t").unwrap();
        let mut col = base.Columns[0].clone();
        col.SetType(astersql_parser_mysql::r#type::TypeLonglong);
        col.SetFlen(20);
        let precheck = astersql_ddl::persistent_modify_column::related_column_updates(
            &base,
            &base.Columns[0],
            &col,
            |id| {
                f.reader()
                    .get_table(f.db, id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "missing dependent".into())
            },
        )
        .unwrap();
        assert_eq!(precheck.len(), 3);
        let mut job = Job {
            tp: ACTION_MODIFY_COLUMN,
            schema_id: f.db,
            table_id: base.ID,
            schema_name: "test".into(),
            table_name: "t".into(),
            raw_args: serde_json::to_vec(
                &serde_json::json!({"column":col,"old_column_name":col.Name}),
            )
            .unwrap(),
            ..Default::default()
        };
        query(&s, sql);
        let error = f
            .domain
            .ddl()
            .unwrap()
            .submit_persistent_job(&mut job)
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        reject(&s, "alter table t modify column a bigint not null", reason);
        for name in ["t", "$mlog$t", "mv1", "$mlog$mv1"] {
            let table = f.domain.table_by_name("test", name).unwrap();
            assert_eq!(
                f.reader()
                    .get_table(f.db, table.ID)
                    .unwrap()
                    .unwrap()
                    .Columns[0]
                    .GetType(),
                astersql_parser_mysql::r#type::TypeLong
            );
        }
    }
}

#[test]
fn nested_depth_limit() {
    let (f, s) = setup(&["create table t(a int not null)", "insert into t values(1)"]);
    let mut parent = "t".to_string();
    for depth in 1..=17 {
        query(&s, &format!("create materialized view log on {parent}(a)"));
        let sql = format!(
            "create materialized view mv{depth}(a,cnt) as select a,count(1) from {parent} group by a"
        );
        if depth == 17 {
            reject(
                &s,
                &sql,
                "materialized view nesting depth exceeds maximum of 16",
            );
            assert!(f.domain.table_by_name("test", "mv17").is_err());
        } else {
            query(&s, &sql);
            parent = format!("mv{depth}");
        }
    }
    assert_eq!(query(&s, "select * from mv16"), vec![vec!["1", "1"]]);
}

#[test]
fn nested_fast_and_dry_run_reject_wrong_log_owner() {
    let (f, s) = nested();
    let mut log = (*f.domain.table_by_name("test", "$mlog$mv_parent").unwrap()).clone();
    log.MaterializedViewLog.as_mut().unwrap().BaseTableID =
        f.domain.table_by_name("test", "t").unwrap().ID;
    super::super::mview_refresh_test::save_meta(&f, log);
    let checkpoint = || {
        query(
            &s,
            "select LAST_SUCCESS_READ_TSO from mysql.tidb_mview_refresh_info order by MVIEW_ID",
        )
    };
    let before = checkpoint();
    for suffix in [" dry run", ""] {
        reject(
            &s,
            &format!("refresh materialized view mv_child fast{suffix}"),
            "materialized view log $mlog$mv_parent does not belong to base table id",
        );
        assert_eq!(checkpoint(), before);
        assert_eq!(
            query(&s, "select * from mv_child order by a"),
            vec![vec!["1", "1"], vec!["2", "1"]]
        );
    }
}

const PARENT_OOP: &str = "refresh materialized view mv_parent complete out of place";

#[test]
#[allow(non_snake_case)]
fn TestBuildMViewRefreshOutOfPlaceCutoverInvolvingSchemaInfo() {
    use super::super::normal_ddl_submit::cutover_involving_tables;
    use astersql_meta_model::*;
    let lookup = |id, tracked| {
        let mut table = TableInfo {
            ID: id,
            Name: astersql_parser_ast::NewCIStr(&format!("t{id}")),
            ..Default::default()
        };
        match id {
            1 => {
                table.MaterializedView = Some(MaterializedViewInfo {
                    BaseTableIDs: vec![2],
                    ..Default::default()
                });
                table.MaterializedViewBase = Some(MaterializedViewBaseInfo {
                    MLogID: 5,
                    MViewIDs: vec![6, 7, 6],
                });
            }
            2 => {
                table.MaterializedViewBase = Some(MaterializedViewBaseInfo {
                    MLogID: 4,
                    MViewIDs: vec![1],
                })
            }
            4 => {
                table.MaterializedViewLog = Some(MaterializedViewLogInfo {
                    BaseTableID: 2,
                    DependentMViewIDs: vec![if tracked { 1 } else { 8 }],
                    ..Default::default()
                })
            }
            _ => {}
        }
        Ok(("test".to_owned(), table))
    };
    for tracked in [true, false] {
        let result = cutover_involving_tables(1, 3, |id| lookup(id, tracked)).unwrap();
        assert!(result.iter().all(|i| i.database == "test"));
        let names: Vec<_> = result.iter().map(|i| i.table.as_str()).collect();
        assert_eq!(
            names,
            if tracked {
                vec!["t1", "t2", "t3", "t4", "t5", "t6", "t7"]
            } else {
                vec!["t1", "t2", "t3", "t5", "t6", "t7"]
            }
        );
    }
    assert!(
        cutover_involving_tables(1, 3, |id| if id == 4 {
            Err("missing log".into())
        } else {
            lookup(id, false)
        })
        .is_err()
    );
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlaceReplacesMLog() {
    let (f, s) = setup(&[
        "create table t(a int not null,b int not null)",
        "insert into t values(1,10),(2,20)",
        "create materialized view log on t(a,b)",
        "create materialized view mv_parent(a,s,cnt) refresh fast as select a,sum(b),count(1) from t group by a",
        "create materialized view log on mv_parent(a,s,cnt) purge next date_add(now(),interval 1 hour)",
    ]);
    let table = |name: &str| f.domain.table_by_name("test", name).unwrap();
    for _ in 0..2 {
        let old = table("mv_parent");
        let log = table("$mlog$mv_parent");
        query(
            &s,
            &format!(
                "update mysql.tidb_mlog_purge_info set LAST_PURGED_TSO=1 where MLOG_ID={}",
                log.ID
            ),
        );
        query(&s, PARENT_OOP);
        let new = table("mv_parent");
        let replacement = table("$mlog$mv_parent");
        assert_ne!(old.ID, new.ID);
        assert_ne!(log.ID, replacement.ID);
        assert_eq!(
            new.MaterializedViewBase.as_ref().unwrap().MLogID,
            replacement.ID
        );
        let mut expected = log.MaterializedViewLog.clone().unwrap();
        expected.BaseTableID = new.ID;
        assert_eq!(
            serde_json::to_value(expected).unwrap(),
            serde_json::to_value(&replacement.MaterializedViewLog).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&log.Columns).unwrap(),
            serde_json::to_value(&replacement.Columns).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&log.Indices).unwrap(),
            serde_json::to_value(&replacement.Indices).unwrap()
        );
        assert!(f.domain.info_schema().TableByID(log.ID).is_none());
        assert!(query(&s, "select * from `$mlog$mv_parent`").is_empty());
        assert!(
            query(
                &s,
                &format!(
                    "select * from mysql.tidb_mlog_purge_info where MLOG_ID={}",
                    log.ID
                )
            )
            .is_empty()
        );
        assert_eq!(
            query(
                &s,
                &format!(
                    "select NEXT_PURGE_UNIX_SECONDS is not null,LAST_PURGED_TSO is null from mysql.tidb_mlog_purge_info where MLOG_ID={}",
                    replacement.ID
                )
            ),
            vec![vec!["1", "1"]]
        );
    }
    query(&s, "insert into t values(3,30)");
    query(&s, "refresh materialized view mv_parent fast");
    assert!(!query(&s, "select * from `$mlog$mv_parent`").is_empty());
    assert!(query(&s, "show tables like '__mv_shadow_%'").is_empty());
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlaceRebindsDependentMaterializedViews() {
    let (f, s) = nested();
    let table = |name: &str| f.domain.table_by_name("test", name).unwrap();
    query(
        &s,
        "create materialized view sibling(a,cnt) as select a,count(1) from mv_parent group by a",
    );
    query(&s, "create materialized view log on mv_child(a,cnt)");
    query(
        &s,
        "create materialized view leaf(a,cnt) as select a,count(1) from mv_child group by a",
    );
    let registered = |name: &str| {
        query(
            &s,
            &format!(
                "select MLOG_ID from mysql.tidb_mview_fast_refresh_source_info where MVIEW_ID={}",
                table(name).ID
            ),
        )
    };
    let old = table("$mlog$mv_parent").ID;
    query(&s, "insert into t values(3,30)");
    query(&s, PARENT_OOP);
    let parent = table("mv_parent");
    for name in ["mv_child", "sibling"] {
        let child = table(name);
        assert!(
            parent
                .MaterializedViewBase
                .as_ref()
                .unwrap()
                .MViewIDs
                .contains(&child.ID)
        );
        assert_eq!(
            child.MaterializedView.as_ref().unwrap().BaseTableIDs,
            [parent.ID]
        );
        assert_eq!(registered(name), vec![vec![old.to_string()]]);
        reject(
            &s,
            &format!("refresh materialized view {name} fast"),
            &format!("[executor:8183]refresh materialized view test.{name} fast:"),
        );
    }
    query(
        &s,
        "refresh materialized view mv_child complete delta apply",
    );
    query(&s, "refresh materialized view leaf fast");
    query(&s, "refresh materialized view sibling complete in place");
    for name in ["mv_child", "sibling"] {
        assert_eq!(
            registered(name),
            vec![vec![table("$mlog$mv_parent").ID.to_string()]]
        );
    }
    query(
        &s,
        "refresh materialized view mv_child complete out of place",
    );
    reject(
        &s,
        "refresh materialized view leaf fast",
        "[executor:8183]refresh materialized view test.leaf fast:",
    );
    query(&s, "refresh materialized view leaf complete delta apply");
    query(&s, "insert into t values(4,40)");
    for name in ["mv_parent", "mv_child", "sibling", "leaf"] {
        query(&s, &format!("refresh materialized view {name} fast"));
    }
    assert_eq!(
        query(&s, "select * from leaf order by a"),
        vec![
            vec!["1", "1"],
            vec!["2", "1"],
            vec!["3", "1"],
            vec!["4", "1"]
        ]
    );
}

#[test]
#[allow(non_snake_case)]
fn TestNestedMViewRefreshSourceInfoRejectsMissingRecords() {
    let (f, s) = nested();
    let id = f.domain.table_by_name("test", "mv_child").unwrap().ID;
    query(
        &s,
        &format!("delete from mysql.tidb_mview_fast_refresh_source_info where MVIEW_ID={id}"),
    );
    let state = || {
        (
            query(
                &s,
                "select * from mysql.tidb_mview_refresh_info order by MVIEW_ID",
            ),
            query(&s, "select * from mv_child order by a"),
        )
    };
    let before = state();
    for mode in [
        "fast",
        "complete in place",
        "complete delta apply",
        "complete out of place",
    ] {
        reject(
            &s,
            &format!("refresh materialized view mv_child {mode}"),
            "input log records are missing",
        );
        assert_eq!(state(), before);
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlaceOutputMLogRollbackAndRetry() {
    use astersql_testkit_testfailpoint::{enable, enable_value_call};
    use std::sync::{Arc, Mutex};
    for point in [
        "mockMViewRefreshOutOfPlaceCutoverAfterMigrateRefreshInfoError",
        "mockMViewRefreshOutOfPlaceCutoverAfterMetadataError",
    ] {
        let (f, s) = nested();
        let state = || {
            (
                query(
                    &s,
                    "select * from mysql.tidb_mview_refresh_info order by MVIEW_ID",
                ),
                query(
                    &s,
                    "select * from mysql.tidb_mview_fast_refresh_source_info order by MVIEW_ID,MLOG_ID",
                ),
                query(
                    &s,
                    "select * from mysql.tidb_mlog_purge_info order by MLOG_ID",
                ),
                query(
                    &s,
                    "select TABLE_NAME,TIDB_TABLE_ID from information_schema.tables where TABLE_SCHEMA='test' order by TABLE_NAME",
                ),
                query(&s, "select * from mv_parent order by a"),
            )
        };
        let before = state();
        query(&s, "insert into t values(3,30)");
        let path = format!("github.com/pingcap/tidb/pkg/ddl/{point}");
        let fault = enable(&path, "return(rollback)");
        reject(&s, PARENT_OOP, "rollback");
        drop(fault);
        assert_eq!(state(), before);
        query(&s, "refresh materialized view mv_child fast");
        let ids = Arc::new(Mutex::new(Vec::new()));
        let observed = ids.clone();
        let _capture = enable_value_call(
            "github.com/pingcap/tidb/pkg/ddl/mViewOutOfPlaceAllocatedMLog",
            move |id| observed.lock().unwrap().push(id.parse::<i64>().unwrap()),
        );
        let _fault = enable(&path, "1*return(retry)");
        query(&s, PARENT_OOP);
        let ids = ids.lock().unwrap();
        assert!(ids.len() >= 2);
        let log = f.domain.table_by_name("test", "$mlog$mv_parent").unwrap();
        assert!(ids.iter().all(|&id| id > 0 && id == log.ID));
    }
}

// Resume paused workers even when a test assertion unwinds.
struct ScopedPause(astersql_testkit_testfailpoint::PauseGuard);
impl Drop for ScopedPause {
    fn drop(&mut self) {
        self.0.resume();
    }
}
impl std::ops::Deref for ScopedPause {
    type Target = astersql_testkit_testfailpoint::PauseGuard;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
fn enable_pause(name: &str) -> ScopedPause {
    ScopedPause(astersql_testkit_testfailpoint::enable_pause(name))
}

fn run_concurrently(
    f: &Fixture,
    statement: &'static str,
) -> std::thread::JoinHandle<Result<(), String>> {
    let domain = f.domain.clone();
    std::thread::spawn(move || {
        let session = ConcreteSession::new(domain);
        query(&session, "use test");
        query(&session, "set tidb_mview_enable=on");
        session
            .execute(statement)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlaceConcurrentChildFast() {
    use std::time::Duration;
    let (f, s) = nested();
    let child = f.domain.table_by_name("test", "mv_child").unwrap().ID;
    let registered = || {
        query(
            &s,
            &format!(
                "select MLOG_ID from mysql.tidb_mview_fast_refresh_source_info where MVIEW_ID={child}"
            ),
        )
    };
    let before = registered();
    let rows = query(&s, "select * from mv_child order by a");
    query(&s, "insert into t values(3,30)");
    let pause = enable_pause(
        "github.com/pingcap/tidb/pkg/executor/refreshMaterializedViewAfterInsertRefreshHistRunning",
    );
    let worker = run_concurrently(&f, "refresh materialized view mv_child fast");
    assert!(pause.wait_until_reached_timeout(Duration::from_secs(30)));
    let old = f.domain.table_by_name("test", "mv_parent").unwrap().ID;
    let parent = run_concurrently(&f, PARENT_OOP);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while f.domain.table_by_name("test", "mv_parent").unwrap().ID == old
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    pause.resume();
    assert!(worker.join().unwrap().is_err());
    parent.join().unwrap().unwrap();
    assert_ne!(f.domain.table_by_name("test", "mv_parent").unwrap().ID, old);
    assert_eq!(registered(), before);
    assert_eq!(query(&s, "select * from mv_child order by a"), rows);
    query(
        &s,
        "refresh materialized view mv_child complete delta apply",
    );
    query(&s, "refresh materialized view mv_child fast");
    assert_eq!(
        query(&s, "select * from mv_child order by a"),
        vec![vec!["1", "1"], vec!["2", "1"], vec!["3", "1"]]
    );
}

#[test]
#[allow(non_snake_case)]
fn TestMaterializedViewRefreshCompleteOutOfPlacePurgeConcurrency() {
    use astersql_testkit_testfailpoint::enable;
    use std::time::{Duration, Instant};
    const PURGE: &str = "purge materialized view log on mv_parent";
    for (timeout, before_history) in [(true, false), (false, false), (false, true)] {
        let (f, s) = nested();
        let log = || {
            f.domain
                .table_by_name("test", "$mlog$mv_parent")
                .unwrap()
                .ID
        };
        let old = log();
        query(&s, "insert into t values(3,30)");
        query(&s, "refresh materialized view mv_parent fast");
        let before = query(
            &s,
            "select * from mysql.tidb_mlog_purge_info order by MLOG_ID",
        );
        let early = if before_history {
            Some(enable_pause(
                "github.com/pingcap/tidb/pkg/executor/mvMaintainMemQuotaAppliedOnPurgeSession",
            ))
        } else {
            None
        };
        let pause = enable_pause(
            "github.com/pingcap/tidb/pkg/executor/mvMaintainMemQuotaAppliedOnPurgeDeleteSession",
        );
        let purge = run_concurrently(&f, PURGE);
        let first = early.as_ref().unwrap_or(&pause);
        assert!(first.wait_until_reached_timeout(Duration::from_secs(30)));
        reject(&s, PURGE, "[executor:8182]materialized view advisory lock conflict: another purge or materialized view cutover is running");
        let budget = timeout.then(|| {
            enable(
                "github.com/pingcap/tidb/pkg/ddl/mockMViewOutOfPlacePurgeAdvisoryLockTimeout",
                "return(1000)",
            )
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let _retry = astersql_testkit_testfailpoint::enable_value_call(
            "github.com/pingcap/tidb/pkg/ddl/mViewOutOfPlacePurgeAdvisoryLockRetry",
            move |id| {
                let _ = tx.send(id.to_owned());
            },
        );
        let cutover = run_concurrently(&f, PARENT_OOP);
        if let Some(early) = early {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(30)).unwrap(),
                old.to_string()
            );
            early.resume();
            assert!(pause.wait_until_reached_timeout(Duration::from_secs(30)));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let rows = query(
                &s,
                &format!(
                    "select CANCEL_REQUESTED_BY from mysql.tidb_mlog_purge_hist where MLOG_ID={old} and CANCEL_REQUEST_TIME is not null"
                ),
            );
            if !rows.is_empty() {
                assert_eq!(rows, vec![vec!["materialized view cutover"]]);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "purge cancellation was not published"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        if timeout {
            assert!(
                cutover
                    .join()
                    .unwrap()
                    .unwrap_err()
                    .contains("[executor:8182]materialized view advisory lock conflict: refresh materialized view complete OUT OF PLACE cutover for test.mv_parent: timed out waiting for materialized view log purge; retry refresh")
            );
            assert_eq!(log(), old);
            assert_eq!(
                query(
                    &s,
                    "select * from mysql.tidb_mlog_purge_info order by MLOG_ID"
                ),
                before
            );
            drop(budget);
            pause.resume();
            assert!(purge.join().unwrap().unwrap_err().contains("canceled"));
            query(&s, PARENT_OOP);
        } else {
            pause.resume();
            assert!(purge.join().unwrap().unwrap_err().contains("canceled"));
            cutover.join().unwrap().unwrap();
        }
        assert_ne!(log(), old);
        query(&s, PURGE);
    }
}
