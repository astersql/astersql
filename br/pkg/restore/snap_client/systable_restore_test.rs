// Copyright 2026 AsterSQL.
// Copyright 2024 PingCAP, Inc.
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

//! Go-equivalent tests for `systable_restore_test.go`.
//! Domain/SQL boundaries: TableInfo + Mem* fixtures (no kv/domain).
//! 系统表恢复测试：兼容性、权限 collation、stats/renameable 临时表判定。
//! fixture 用最小 Column/TableInfo，聚焦集合成员与命名规则。
//! 增量监控用例锁定系统表变更检测边界。
//! TemporaryTableChecker 相关断言区分 stats 与 renameable 两类前缀。
//! 对齐 Go `systable_restore_test.go`。
//! col/table 辅助快速构造列与表，聚焦名称而非完整 schema。
//! 兼容性用例覆盖可恢复与不可恢复系统表判定。
//! 权限表 collation 用例锁定 SQL 配对生成。
//! 增量监控用例确保系统表变更可被察觉。
//! IsStatsTemporaryTable 与 renameable 判定用例互不干扰。
//! GetDbNameIf* 返回值决定后续恢复写入目标库。
//! TemporaryTableChecker 综合路径覆盖两类临时表。
//! 失败断言优先检查布尔结果与库名，不依赖日志。
//! 集合增删若导致测试失败，应同步更新实现集合。
//! 与 Go 测试保持场景名可检索。
//! 补充要点1：col/table 辅助快速构造列与表，聚焦名称而非完整 schema。
//! 补充要点2：兼容性用例覆盖可恢复与不可恢复系统表判定。

use std::collections::HashMap;

use astersql_parser_mysql::r#type::{TypeSet, TypeVarchar};
use astersql_parser_types::NewFieldType;

use crate::client::NewRestoreClientForTest;
use crate::export_test::NewTemporaryTableChecker;
use crate::stubs::{Error, TemporaryDBName, model};
use crate::systable_restore::{
    CheckSysTableCompatibility, GenerateMoveRenamedTableSQLPair,
    GetDBNameIfRenameableSysTemporaryTable, GetDBNameIfStatsTemporaryTable,
    IsRenameableSysTemporaryTable, IsStatsTemporaryTable, NotifyUpdateAllUsersPrivilege,
    checkSysTableColumnCollateCompatibility, collateCompatibilityTables, isUnrecoverableTable,
};

/// `col`：承担本模块局部职责，输入输出与错误语义需与 Go 对齐。
/// 留意空集合、取消上下文与默认值是否保持一致。
fn col(name: &str, collate: &str) -> model::ColumnInfo {
    model::ColumnInfo {
        Name: model::CIStr::new(name),
        Collate: collate.into(),
        ..Default::default()
    }
}

fn typed_col(name: &str, collate: &str, field_type: u8) -> model::ColumnInfo {
    model::ColumnInfo {
        Name: model::CIStr::new(name),
        Collate: collate.into(),
        FieldType: NewFieldType(field_type),
    }
}

/// `table`：承担本模块局部职责，输入输出与错误语义需与 Go 对齐。
/// 留意空集合、取消上下文与默认值是否保持一致。
fn table(name: &str, columns: Vec<model::ColumnInfo>) -> model::TableInfo {
    model::TableInfo {
        Name: model::CIStr::new(name),
        Columns: columns,
        ..Default::default()
    }
}

#[test]
fn masking_policy_and_materialized_view_maintenance_tables_are_unrecoverable() {
    for table_name in [
        "tidb_masking_policy",
        "tidb_mview_refresh_info",
        "tidb_mview_fast_refresh_source_info",
        "tidb_mlog_purge_info",
        "tidb_mview_refresh_hist",
        "tidb_mview_refresh_alert",
        "tidb_mlog_purge_hist",
    ] {
        assert!(
            isUnrecoverableTable("mysql", table_name),
            "mysql.{table_name} contains cluster-local IDs and TSOs"
        );
    }
}

/// TestCheckSysTableCompatibility — Go `TestCheckSysTableCompatibility`.
/// Rust API takes TableInfo slices (Go takes Domain + metautil.Table).
#[test]
/// 测试 `test_check_sys_table_compatibility`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_check_sys_table_compatibility() {
    use astersql_parser_types::mysql::{HasNotNullFlag, NotNullFlag};
    let (backup, target) = upgraded_user_tables();
    assert!(HasNotNullFlag(target.Columns[2].FieldType.GetFlag()));
    assert!(
        !CheckSysTableCompatibility(
            std::slice::from_ref(&target),
            std::slice::from_ref(&backup),
            false
        )
        .unwrap()
    );
    assert!(!HasNotNullFlag(backup.Columns[2].FieldType.GetFlag()));
    let mut nullable_host = target.clone();
    nullable_host.Columns[0].FieldType.DelFlag(NotNullFlag);
    let err = CheckSysTableCompatibility(&[target], &[nullable_host], false).unwrap_err();
    assert_eq!(err.code, Some("BR:Restore:ErrRestoreIncompatibleSys"));

    let user = table(
        "user",
        vec![
            col("host", "utf8mb4_bin"),
            col("user", "utf8mb4_bin"),
            col("Select_priv", "utf8mb4_general_ci"),
            col("Insert_priv", "utf8mb4_general_ci"),
            col("a", "utf8mb4_bin"),
            col("b", "utf8mb4_bin"),
        ],
    );

    // A newer target mysql.user may have extra columns: compatible, but physical load is disabled.
    let mut down_more = user.clone();
    down_more.Columns.push(col("new-name", "utf8mb4_bin"));
    assert!(!CheckSysTableCompatibility(&[down_more], &[user.clone()], false).unwrap());

    // A backup mysql.user with columns missing from the target is incompatible.
    let mut up_more = user.clone();
    up_more.Columns.push(col("new-name", "utf8mb4_bin"));
    assert!(CheckSysTableCompatibility(&[user.clone()], &[up_more], false).is_err());

    // column order mismatch (same count) → can load
    let mut swapped = user.clone();
    swapped.Columns.swap(4, 5);
    assert!(CheckSysTableCompatibility(&[user.clone()], &[swapped], false).unwrap());

    // compatible equal → true
    assert!(CheckSysTableCompatibility(&[user.clone()], &[user.clone()], false).unwrap());

    let db = table(
        "db",
        vec![
            col("host", "utf8mb4_bin"),
            col("db", "utf8mb4_general_ci"),
            col("user", "utf8mb4_bin"),
        ],
    );

    // The one migration exception is upstream utf8mb4_bin -> downstream
    // utf8mb4_general_ci. It is logically compatible, but disables physical load.
    let mut db_bad = db.clone();
    db_bad.Columns[1].Collate = "utf8mb4_bin".into();
    assert!(!CheckSysTableCompatibility(&[db.clone()], &[db_bad.clone()], true).unwrap());

    // Without the migration exception, the same mismatch is incompatible.
    assert!(CheckSysTableCompatibility(&[db.clone()], &[db_bad], false).is_err());

    // Host is not in the exception's column set, so a mismatch is incompatible.
    let mut db_host = db.clone();
    db_host.Columns[0].Collate = "utf8mb4_general_ci".into();
    assert!(CheckSysTableCompatibility(&[db.clone()], &[db_host], true).is_err());

    let mut db_unicode = db.clone();
    db_unicode.Columns[1].Collate = "utf8mb4_unicode_ci".into();
    assert!(CheckSysTableCompatibility(&[db], &[db_unicode], true).is_err());
}

#[test]
fn system_table_compatibility_only_allows_configured_missing_columns() {
    let user = table(
        "user",
        vec![
            col("host", "utf8mb4_bin"),
            col("super_priv", "utf8mb4_bin"),
            col("operate_view_priv", "utf8mb4_bin"),
        ],
    );
    let old_user = table(
        "user",
        vec![col("host", "utf8mb4_bin"), col("super_priv", "utf8mb4_bin")],
    );
    assert!(!CheckSysTableCompatibility(&[user.clone()], &[old_user], false).unwrap());

    let old_user_without_dependency = table("user", vec![col("host", "utf8mb4_bin")]);
    assert!(
        CheckSysTableCompatibility(&[user], &[old_user_without_dependency], false).is_err(),
        "operate_view_priv requires super_priv in the backup"
    );

    let db = table(
        "db",
        vec![
            col("host", "utf8mb4_bin"),
            col("operate_view_priv", "utf8mb4_bin"),
        ],
    );
    let old_db = table("db", vec![col("host", "utf8mb4_bin")]);
    assert!(!CheckSysTableCompatibility(&[db], &[old_db], false).unwrap());

    let bind_info = table(
        "bind_info",
        vec![
            col("source", "utf8mb4_bin"),
            col("last_used_date", "utf8mb4_bin"),
        ],
    );
    let old_bind_info = table("bind_info", vec![col("source", "utf8mb4_bin")]);
    assert!(!CheckSysTableCompatibility(&[bind_info.clone()], &[old_bind_info], false).unwrap());
    let bind_info_without_source = table("bind_info", vec![col("last_used_date", "utf8mb4_bin")]);
    assert!(CheckSysTableCompatibility(&[bind_info], &[bind_info_without_source], false).is_err());

    let mut downstream_table_priv = typed_col("table_priv", "utf8mb4_bin", TypeSet);
    downstream_table_priv
        .FieldType
        .SetElems(vec!["Select".into(), "Operate View".into()]);
    let mut upstream_table_priv = typed_col("table_priv", "utf8mb4_bin", TypeSet);
    upstream_table_priv
        .FieldType
        .SetElems(vec!["Select".into()]);
    assert!(
        CheckSysTableCompatibility(
            &[table("tables_priv", vec![downstream_table_priv.clone()])],
            &[table("tables_priv", vec![upstream_table_priv])],
            false,
        )
        .unwrap()
    );

    let mut future_table_priv = typed_col("table_priv", "utf8mb4_bin", TypeSet);
    future_table_priv
        .FieldType
        .SetElems(vec!["Select".into(), "Future Priv".into()]);
    assert!(
        CheckSysTableCompatibility(
            &[table("tables_priv", vec![downstream_table_priv])],
            &[table("tables_priv", vec![future_table_priv])],
            false,
        )
        .is_err()
    );

    let mut downstream_db_name = typed_col("db", "utf8mb4_bin", TypeVarchar);
    downstream_db_name.FieldType.SetFlen(64);
    let mut upstream_db_name = downstream_db_name.clone();
    upstream_db_name.FieldType.SetFlen(2_000);
    assert!(
        CheckSysTableCompatibility(
            &[table("db", vec![downstream_db_name])],
            &[table("db", vec![upstream_db_name])],
            true,
        )
        .is_err()
    );
}

#[test]
fn system_table_replace_columns_match_go_compatibility_expressions() {
    use crate::systable_restore::{BuildSystemTableReplaceColumns, BuildSystemTableReplaceSQL};

    let user = table(
        "user",
        vec![
            col("host", "utf8mb4_bin"),
            col("super_priv", "utf8mb4_bin"),
            col("operate_view_priv", "utf8mb4_bin"),
        ],
    );
    let old_user = table(
        "user",
        vec![col("host", "utf8mb4_bin"), col("super_priv", "utf8mb4_bin")],
    );
    let (column_names, column_expressions) =
        BuildSystemTableReplaceColumns("mysql", "user", &old_user, &user).unwrap();
    assert_eq!(column_names.len(), column_expressions.len());
    assert!(column_names.contains(&"`operate_view_priv`".to_string()));
    assert!(column_expressions.contains(&"IF(`Super_priv` = 'Y', 'Y', 'N')".to_string()));
    let sql =
        BuildSystemTableReplaceSQL("mysql", &TemporaryDBName("mysql"), "user", &old_user, &user)
            .unwrap();
    assert!(sql.starts_with("REPLACE INTO `mysql`.`user`("));
    assert!(sql.contains("IF(`Super_priv` = 'Y', 'Y', 'N')"));
    assert!(sql.ends_with("FROM `__TiDB_BR_Temporary_mysql`.`user`;"));

    let old_user_without_dependency = table("user", vec![col("host", "utf8mb4_bin")]);
    assert!(
        BuildSystemTableReplaceColumns("mysql", "user", &old_user_without_dependency, &user,)
            .is_err()
    );

    let db = table(
        "db",
        vec![
            col("host", "utf8mb4_bin"),
            col("operate_view_priv", "utf8mb4_bin"),
        ],
    );
    let old_db = table("db", vec![col("host", "utf8mb4_bin")]);
    let (column_names, column_expressions) =
        BuildSystemTableReplaceColumns("mysql", "db", &old_db, &db).unwrap();
    assert_eq!(column_names.len(), column_expressions.len());
    assert!(column_expressions.contains(&"'N'".to_string()));

    let bind_info = table(
        "bind_info",
        vec![
            col("source", "utf8mb4_bin"),
            col("last_used_date", "utf8mb4_bin"),
        ],
    );
    let old_bind_info = table("bind_info", vec![col("source", "utf8mb4_bin")]);
    let (_, column_expressions) =
        BuildSystemTableReplaceColumns("mysql", "bind_info", &old_bind_info, &bind_info).unwrap();
    assert!(column_expressions.contains(&"NULL".to_string()));

    let mut future_user = user.clone();
    future_user.Columns.push(col("future_priv", "utf8mb4_bin"));
    let (column_names, column_expressions) =
        BuildSystemTableReplaceColumns("mysql", "user", &old_user, &future_user).unwrap();
    assert_eq!(column_names.len(), column_expressions.len());
    assert!(!column_names.contains(&"`future_priv`".to_string()));

    let backup_with_future = table(
        "user",
        vec![
            col("host", "utf8mb4_bin"),
            col("super_priv", "utf8mb4_bin"),
            col("future_priv", "utf8mb4_bin"),
        ],
    );
    assert!(BuildSystemTableReplaceColumns("mysql", "user", &backup_with_future, &user).is_err());
}

/// TestCheckPrivilegeTableRowsCollateCompatibility — Go SQL path.
/// Production exposes collate SQL pairs + switch; assert pair shapes and column sets.
#[test]
/// 测试 `test_check_privilege_table_rows_collate_compatibility`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_check_privilege_table_rows_collate_compatibility() {
    let mut rc = NewRestoreClientForTest();
    rc.SetCheckPrivilegeTableRowsCollateCompatibility(true);
    assert!(rc.GetCheckPrivilegeTableRowsCollateCompatibility());

    let tables = collateCompatibilityTables();
    let mysql = tables.get("mysql").expect("mysql");
    let db = mysql.get("db").expect("db");
    assert!(
        db.upstreamCollateSQL
            .contains("__TiDB_BR_Temporary_mysql.db")
    );
    assert!(
        db.downstreamCollateSQL
            .contains("COLLATE utf8mb4_general_ci")
    );
    assert!(db.columns.contains("db"));

    let tables_priv = mysql.get("tables_priv").expect("tables_priv");
    assert!(tables_priv.columns.contains("db"));
    assert!(tables_priv.columns.contains("table_name"));

    let columns_priv = mysql.get("columns_priv").expect("columns_priv");
    assert!(columns_priv.columns.contains("column_name"));

    use crate::systable_restore::SystemTableExecutor;
    struct Privileges {
        rows: Vec<Vec<&'static str>>,
        queries: Vec<String>,
        writes: usize,
    }
    impl SystemTableExecutor for Privileges {
        fn query_count(&mut self, sql: &str) -> Result<Option<i64>, Error> {
            self.queries.push(sql.into());
            let count = if sql.contains("GROUP BY") {
                self.rows
                    .iter()
                    .map(|row| {
                        // Only DB differs in these ASCII fixtures.
                        (row[0], row[1].to_ascii_lowercase(), &row[2..])
                    })
                    .collect::<std::collections::HashSet<_>>()
                    .len()
            } else {
                self.rows.len()
            };
            Ok(Some(count as i64))
        }
        fn execute(&mut self, sql: &str) -> Result<(), Error> {
            assert!(sql.contains("REPLACE"));
            self.writes += 1;
            Ok(())
        }
    }
    for (name, width) in [("db", 3), ("tables_priv", 4), ("columns_priv", 5)] {
        let names = ["Host", "DB", "User", "Table_name", "Column_name"];
        let upstream = table(
            name,
            names[..width]
                .iter()
                .map(|n| col(n, "utf8mb4_bin"))
                .collect(),
        );
        let mut downstream = upstream.clone();
        downstream.Columns.reverse();
        let mut session = Privileges {
            rows: ["test", "Test"]
                .map(|db| ["%", db, "newroot", "ta1", "ca1"][..width].to_vec())
                .into(),
            queries: vec![],
            writes: 0,
        };
        let restore =
            |session: &mut Privileges, source: &model::TableInfo, target: &model::TableInfo| {
                rc.ReplaceTemporaryTableToSystable(
                    session,
                    "mysql",
                    "__TiDB_BR_Temporary_mysql",
                    source,
                    target,
                )
            };
        restore(&mut session, &upstream, &downstream).unwrap();
        assert_eq!(session.writes, 1);
        assert!(session.queries.is_empty());

        let mut missing_up = upstream.clone();
        let mut missing_down = downstream.clone();
        missing_up.Columns.retain(|c| c.Name.L != "db");
        missing_down.Columns.retain(|c| c.Name.L != "db");
        assert!(restore(&mut session, &missing_up, &downstream).is_err());
        assert!(restore(&mut session, &upstream, &missing_down).is_err());
        let mut unsupported = upstream.clone();
        unsupported.Columns[1].Collate = "utf8mb4_unicode_ci".into();
        assert!(restore(&mut session, &unsupported, &unsupported.clone()).is_err());
        assert!(session.queries.is_empty());

        let pair = &mysql[name];
        for column in &mut downstream.Columns {
            if pair.columns.contains(column.Name.L.as_str()) {
                column.Collate = "utf8mb4_general_ci".into();
            }
        }
        let err = restore(&mut session, &upstream, &downstream).unwrap_err();
        assert!(err.to_string().contains("duplicated rows"));
        assert_eq!(
            session.queries,
            [pair.upstreamCollateSQL, pair.downstreamCollateSQL]
        );
        session.queries.clear();
        let err = restore(&mut session, &downstream, &upstream).unwrap_err();
        assert!(
            err.to_string()
                .contains("collate is utf8mb4_bin but should be utf8mb4_general_ci")
        );
        assert_eq!(session.writes, 1);
        session.rows.retain(|row| row[1] != "Test");
        restore(&mut session, &downstream, &downstream.clone()).unwrap();
        assert!(session.queries.is_empty());
        assert_eq!(session.writes, 2);
        restore(&mut session, &upstream, &downstream).unwrap();
        assert_eq!(session.writes, 3);
        assert_eq!(
            session.queries,
            [pair.upstreamCollateSQL, pair.downstreamCollateSQL]
        );

        if width > 3 {
            // A mixed schema must match by column name, even after reordering.
            let mut mixed = upstream.clone();
            mixed.Columns[1].Collate = "utf8mb4_general_ci".into();
            let mut reordered = mixed.clone();
            reordered.Columns.reverse();
            session.queries.clear();
            restore(&mut session, &mixed, &reordered).unwrap();
            assert!(session.queries.is_empty());
            assert!(restore(&mut session, &upstream, &reordered).is_err());
        }
        let writes = session.writes;
        let mut unchecked = NewRestoreClientForTest();
        unchecked.SetCheckPrivilegeTableRowsCollateCompatibility(false);
        session.queries.clear();
        unchecked
            .ReplaceTemporaryTableToSystable(
                &mut session,
                "mysql",
                "__TiDB_BR_Temporary_mysql",
                &downstream,
                &upstream,
            )
            .unwrap();
        assert!(session.queries.is_empty());
        assert_eq!(session.writes, writes + 1);
    }

    // The helper accepts only the exact Go migration direction and table column.
    assert!(!checkSysTableColumnCollateCompatibility(
        "mysql",
        "db",
        "db",
        "utf8mb4_bin",
        "utf8mb4_bin",
    ));
    assert!(checkSysTableColumnCollateCompatibility(
        "mysql",
        "db",
        "db",
        "utf8mb4_bin",
        "utf8mb4_general_ci",
    ));
    assert!(!checkSysTableColumnCollateCompatibility(
        "mysql",
        "db",
        "host",
        "utf8mb4_bin",
        "utf8mb4_general_ci",
    ));
    assert!(!checkSysTableColumnCollateCompatibility(
        "mysql",
        "tables_priv",
        "column_name",
        "utf8mb4_bin",
        "utf8mb4_general_ci",
    ));
    assert!(!checkSysTableColumnCollateCompatibility(
        "sys",
        "db",
        "db",
        "utf8mb4_bin",
        "utf8mb4_general_ci",
    ));
}

/// Monitor the authoritative bootstrap migration introduced by Go #69724.
#[test]
/// 测试 `test_monitor_the_system_table_incremental`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_monitor_the_system_table_incremental() {
    assert_eq!(
        astersql_session::upgrade_def::upgradeToVerFunctions
            .last()
            .unwrap()
            .version,
        322
    );
    use crate::systable_restore::SchemaVersionPairT;
    let pair = SchemaVersionPairT {
        UpstreamVersionMajor: 7,
        UpstreamVersionMinor: 5,
        DownstreamVersionMajor: 8,
        DownstreamVersionMinor: 0,
    };
    assert_eq!(pair.UpstreamVersion(), "7.5");
    assert_eq!(pair.DownstreamVersion(), "8.0");
}

/// TestIsStatsTemporaryTable — Go `TestIsStatsTemporaryTable`.
#[test]
/// 测试 `test_is_stats_temporary_table`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_is_stats_temporary_table() {
    assert!(IsStatsTemporaryTable(
        &TemporaryDBName("mysql"),
        "stats_meta"
    ));
    assert!(!IsStatsTemporaryTable("mysql", "stats_meta"));
    assert!(!IsStatsTemporaryTable(
        &TemporaryDBName("mysql"),
        "not_stats"
    ));
}

/// TestGetDBNameIfStatsTemporaryTable — Go `TestGetDBNameIfStatsTemporaryTable`.
#[test]
/// 测试 `test_get_db_name_if_stats_temporary_table`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_get_db_name_if_stats_temporary_table() {
    let (db, ok) = GetDBNameIfStatsTemporaryTable(&TemporaryDBName("mysql"), "stats_meta");
    assert!(ok);
    assert_eq!(db, "mysql");
    let (db, ok) = GetDBNameIfStatsTemporaryTable("mysql", "stats_meta");
    assert!(!ok);
    assert!(db.is_empty());
}

/// TestTemporaryTableCheckerForStatsTemporaryTable — Go same.
#[test]
/// 测试 `test_temporary_table_checker_for_stats_temporary_table`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_temporary_table_checker_for_stats_temporary_table() {
    let checker = NewTemporaryTableChecker(true, false);
    let (db, ok) = checker.CheckTemporaryTables(&TemporaryDBName("mysql"), "stats_meta");
    assert!(ok);
    assert_eq!(db, "mysql");
    let (_, ok) = checker.CheckTemporaryTables(&TemporaryDBName("mysql"), "user");
    assert!(!ok);

    let checker_off = NewTemporaryTableChecker(false, false);
    let (_, ok) = checker_off.CheckTemporaryTables(&TemporaryDBName("mysql"), "stats_meta");
    assert!(!ok);
}

/// TestIsRenameableSysTemporaryTable — Go same.
#[test]
/// 测试 `test_is_renameable_sys_temporary_table`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_is_renameable_sys_temporary_table() {
    assert!(IsRenameableSysTemporaryTable(
        &TemporaryDBName("mysql"),
        "user"
    ));
    assert!(!IsRenameableSysTemporaryTable("mysql", "user"));
}

/// TestGetDBNameIfRenameableSysTemporaryTable — Go same.
#[test]
/// 测试 `test_get_db_name_if_renameable_sys_temporary_table`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_get_db_name_if_renameable_sys_temporary_table() {
    let (db, ok) = GetDBNameIfRenameableSysTemporaryTable(&TemporaryDBName("mysql"), "user");
    assert!(ok);
    assert_eq!(db, "mysql");
    let (_, ok) = GetDBNameIfRenameableSysTemporaryTable("mysql", "user");
    assert!(!ok);
}

/// TestTemporaryTableCheckerForRenameableSysTemporaryTable — Go same.
#[test]
/// 测试 `test_temporary_table_checker_for_renameable_sys_temporary_table`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_temporary_table_checker_for_renameable_sys_temporary_table() {
    let checker = NewTemporaryTableChecker(false, true);
    let (db, ok) = checker.CheckTemporaryTables(&TemporaryDBName("mysql"), "user");
    assert!(ok);
    assert_eq!(db, "mysql");
    let (_, ok) = checker.CheckTemporaryTables(&TemporaryDBName("mysql"), "stats_meta");
    assert!(!ok);
}

/// TestTemporaryTableChecker — Go both flags.
#[test]
/// 测试 `test_temporary_table_checker`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_temporary_table_checker() {
    let checker = NewTemporaryTableChecker(true, true);
    assert!(
        checker
            .CheckTemporaryTables(&TemporaryDBName("mysql"), "stats_meta")
            .1
    );
    assert!(
        checker
            .CheckTemporaryTables(&TemporaryDBName("mysql"), "user")
            .1
    );
    assert!(
        !checker
            .CheckTemporaryTables(&TemporaryDBName("mysql"), "unknown")
            .1
    );
    assert!(isUnrecoverableTable("mysql", "tidb"));
    assert!(isUnrecoverableTable("workload_schema", "anything"));
}

/// TestGenerateMoveRenamedTableSQLPair — Go same.
#[test]
/// 测试 `test_generate_move_renamed_table_sql_pair`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_generate_move_renamed_table_sql_pair() {
    let sql = GenerateMoveRenamedTableSQLPair(
        99,
        &HashMap::from([("mysql".into(), HashMap::from([("stats_meta".into(), ())]))]),
    );
    assert!(sql.starts_with("RENAME TABLE"));
    assert!(sql.contains("stats_meta_deleted_99"));
    assert!(sql.contains(&TemporaryDBName("mysql")));
}

/// TestNotifyUpdateAllUsersPrivilege — Go same.
#[test]
/// 测试 `test_notify_update_all_users_privilege`：锁定与 Go 对应场景一致的可观察行为。
/// 关注前置 fixture、断言边界与失败时不应产生的副作用。
fn test_notify_update_all_users_privilege() {
    NotifyUpdateAllUsersPrivilege(
        HashMap::from([("mysql".into(), HashMap::from([("user".into(), ())]))]),
        || Ok(()),
    )
    .unwrap();
    let err = NotifyUpdateAllUsersPrivilege(
        HashMap::from([("mysql".into(), HashMap::from([("user".into(), ())]))]),
        || Err(Error::new("flush failed")),
    )
    .unwrap_err();
    assert!(err.msg.contains("flush privileges") || err.msg.contains("flush failed"));
}

#[test]
fn monitor_analyze_defaults_bootstrap_version() {
    // #69886 renumbered this migration from 263 to 283. Later migrations
    // belong to their own source tasks; the supported table must include it.
    let last = astersql_session::upgrade_def::upgradeToVerFunctions
        .last()
        .unwrap()
        .version;
    assert!(last >= astersql_session::upgrade_def::version284);
    assert!(
        astersql_session::upgrade_def::upgradeToVerFunctions
            .iter()
            .any(|entry| entry.version == 283)
    );
    assert!(
        astersql_session::upgrade_def::upgradeToVerFunctions
            .iter()
            .any(|entry| entry.version == 284)
    );
    assert!(
        astersql_session::upgrade_def::upgradeToVerFunctions
            .iter()
            .any(|entry| entry.version == 319)
    );
    // SAFETY: this test only reads the compatibility version variable.
    assert_eq!(last, unsafe {
        astersql_session::upgrade_def::currentBootstrapVersion
    });
}

fn upgraded_user_tables() -> (model::TableInfo, model::TableInfo) {
    use astersql_parser_types::mysql::{NotNullFlag, TypeEnum};
    let mut target = table(
        "user",
        vec![
            typed_col("Host", "utf8mb4_bin", TypeVarchar),
            typed_col("User", "utf8mb4_bin", TypeVarchar),
            typed_col("CREATE_TABLESPACE_PRIV", "utf8mb4_bin", TypeEnum),
        ],
    );
    target.Columns[2]
        .FieldType
        .SetElems(vec!["N".into(), "Y".into()]);
    for column in &mut target.Columns {
        column.FieldType.AddFlag(NotNullFlag);
    }
    let mut backup = target.clone();
    backup.Columns[2].Name = model::CIStr::new("Create_tablespace_priv");
    backup.Columns[2].FieldType.DelFlag(NotNullFlag);
    (backup, target)
}

#[test]
fn TestRestoreSystemSchemasRejectsNullInUpgradedNullableColumn() {
    use crate::systable_restore::{ReplaceTemporaryTableToSystable, SystemTableExecutor};
    struct RestoreSession {
        temporary: (&'static str, &'static str, Option<char>),
        users: Vec<(&'static str, &'static str, char)>,
    }
    impl SystemTableExecutor for RestoreSession {
        fn query_count(&mut self, sql: &str) -> Result<Option<i64>, Error> {
            assert_eq!(
                sql,
                "SELECT COUNT(1) FROM `__tidb_br_temporary_mysql`.`user` WHERE `create_tablespace_priv` IS NULL"
            );
            Ok(Some(i64::from(self.temporary.2.is_none())))
        }
        fn execute(&mut self, sql: &str) -> Result<(), Error> {
            assert_eq!(
                sql,
                "REPLACE INTO `mysql`.`user`(`host`,`user`,`create_tablespace_priv`) SELECT `host`,`user`,`create_tablespace_priv` FROM `__tidb_br_temporary_mysql`.`user`;"
            );
            let (host, name, privilege) = self.temporary;
            // Empty sql_mode would silently coerce NULL to the implicit default.
            self.users.push((host, name, privilege.unwrap_or('N')));
            Ok(())
        }
    }
    let (backup, target) = upgraded_user_tables();
    let restore = |session: &mut RestoreSession| {
        ReplaceTemporaryTableToSystable(
            session,
            "mysql",
            &TemporaryDBName("mysql").to_lowercase(),
            &backup,
            &target,
        )
    };
    let mut session = RestoreSession {
        temporary: ("%", "br_restore_null_tablespace", None),
        users: vec![],
    };
    let err = restore(&mut session).unwrap_err();
    assert_eq!(err.code, Some("BR:Restore:ErrRestoreIncompatibleSys"));
    assert!(
        err.msg
            .contains("1 rows of mysql.user in backup data have NULL in Create_tablespace_priv")
    );
    assert!(session.users.is_empty());
    session.temporary = ("%", "br_restore_tablespace", Some('Y'));
    restore(&mut session).unwrap();
    assert_eq!(session.users, [("%", "br_restore_tablespace", 'Y')]);
}

#[test]
fn upgraded_nullable_count_errors_prevent_replace() {
    use crate::systable_restore::{ReplaceTemporaryTableToSystable, SystemTableExecutor};
    struct CountSession(Result<Option<i64>, Error>);
    impl SystemTableExecutor for CountSession {
        fn query_count(&mut self, sql: &str) -> Result<Option<i64>, Error> {
            assert_eq!(
                sql,
                "SELECT COUNT(1) FROM `tmp`.`user` WHERE `create_tablespace_priv` IS NULL OR `file_priv` IS NULL"
            );
            self.0.clone()
        }
        fn execute(&mut self, _: &str) -> Result<(), Error> {
            panic!("unexpected REPLACE")
        }
    }
    let (mut backup, mut target) = upgraded_user_tables();
    let mut file = backup.Columns[2].clone();
    file.Name = model::CIStr::new("File_priv");
    backup.Columns.push(file.clone());
    file.FieldType
        .AddFlag(astersql_parser_types::mysql::NotNullFlag);
    target.Columns.insert(0, file);
    let restore = |result| {
        ReplaceTemporaryTableToSystable(&mut CountSession(result), "mysql", "tmp", &backup, &target)
            .unwrap_err()
    };
    assert_eq!(
        restore(Ok(None)).msg,
        "failed to count NULL values in mysql.user"
    );
    let err = restore(Err(Error::with_code("query", "unavailable")));
    assert_eq!(err.code, Some("query"));
    assert_eq!(
        err.msg,
        "failed to count NULL values in mysql.user: unavailable"
    );
    assert!(restore(Ok(Some(2))).msg.contains(
        "2 rows of mysql.user in backup data have NULL in Create_tablespace_priv, File_priv"
    ));
}

#[test]
fn upgraded_nullable_only_relaxes_nullability_for_user_privileges() {
    for name in [
        "create_role_priv",
        "drop_role_priv",
        "account_locked",
        "shutdown_priv",
        "reload_priv",
        "file_priv",
        "config_priv",
        "create_tablespace_priv",
    ] {
        let (mut backup, mut target) = upgraded_user_tables();
        backup.Columns[2].Name = model::CIStr::new(name);
        target.Columns[2].Name = model::CIStr::new(name);
        let check = |down: &model::TableInfo, up: &model::TableInfo| {
            CheckSysTableCompatibility(std::slice::from_ref(down), std::slice::from_ref(up), false)
        };
        assert!(!check(&target, &backup).unwrap(), "{name}");
        assert!(check(&backup, &target).unwrap(), "{name}");
        let mut incompatible = backup.clone();
        incompatible.Columns[2].FieldType.SetElems(vec!["X".into()]);
        assert!(check(&target, &incompatible).is_err());
        backup.Name = model::CIStr::new("db");
        target.Name = backup.Name.clone();
        assert!(check(&target, &backup).is_err());
    }
}
