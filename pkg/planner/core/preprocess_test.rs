// Copyright 2026 AsterSQL.
// Copyright 2017 PingCAP, Inc.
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

// 预处理（preprocess）阶段单元测试。
//
// 覆盖列/索引选项校验、CREATE TABLE 语法检查、表别名冲突、
// SQL 末尾分号擦除，以及为 SELECT 注入额外 Limit 的边界行为。

use std::collections::HashMap;

use crate::planbuilder::Statement;
use crate::preprocess::{
    ColumnDef, ColumnOption, EraseLastSemicolonInSQL, IndexOption, IndexPart, Preprocess,
    PreprocessNode, TableName, TableOption, TryAddExtraLimit, TypeDelete, TypeInsert, TypeSelect,
    TypeUpdate, bindableStmtType, checkAutoIncrementOp, checkColumn, checkColumnOptions,
    checkIndexInfo, checkIndexOptions, checkIndexSpecs, checkTableEngine, isTableAliasDuplicate,
    preprocessor,
};
use crate::task::{PlanKind, PlanNode};

/// 构造带给定选项的列定义，便于断言校验函数。
fn column(name: &str, data_type: &str, options: Vec<ColumnOption>) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type: data_type.to_owned(),
        generated: options.contains(&ColumnOption::Generated),
        stored: false,
        options,
    }
}

#[test]
/// 验证自增、空值冲突、索引部件与向量/全局索引选项等规则边界。
fn validator_preserves_column_and_index_rules() {
    let auto = column(
        "id",
        "bigint",
        vec![ColumnOption::NotNull, ColumnOption::AutoIncrement],
    );
    assert!(checkAutoIncrementOp(&auto, 0).expect("valid auto increment"));
    assert!(checkColumn(&auto).is_ok());
    assert!(
        checkAutoIncrementOp(
            &column("id", "varchar", vec![ColumnOption::AutoIncrement]),
            0
        )
        .is_err()
    );
    assert!(checkColumnOptions(false, &[ColumnOption::Null, ColumnOption::NotNull]).is_err());
    assert!(checkColumnOptions(true, &[ColumnOption::AutoRandom]).is_err());

    let parts = vec![
        IndexPart {
            column: "a".to_owned(),
            length: None,
            expression: None,
        },
        IndexPart {
            column: "b".to_owned(),
            length: Some(8),
            expression: None,
        },
    ];
    assert!(checkIndexSpecs(&IndexOption::default(), &parts).is_ok());
    assert!(checkIndexInfo("idx_ab", &parts).is_ok());
    assert!(checkIndexInfo("idx", &[parts[0].clone(), parts[0].clone()]).is_err());
    assert!(
        checkIndexOptions(
            false,
            &IndexOption {
                index_type: "vector".to_owned(),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        checkIndexOptions(
            true,
            &IndexOption {
                global: true,
                ..Default::default()
            }
        )
        .is_err()
    );
}

#[test]
/// CREATE TABLE 预处理应通过合法引擎/主键定义，并拒绝重复列名与非法引擎。
fn preprocess_create_table_runs_real_grammar_checks() {
    let table = TableName {
        schema: "test".to_owned(),
        name: "t".to_owned(),
        ..Default::default()
    };
    let node = PreprocessNode::CreateTable {
        table: table.clone(),
        columns: vec![column("id", "bigint", vec![ColumnOption::PrimaryKey])],
        constraints: Vec::new(),
        options: vec![TableOption::Engine("InnoDB".to_owned())],
    };
    assert!(Preprocess(&node, HashMap::new(), &[]).is_ok());

    // 列名大小写不敏感，a/A 视为重复。
    let duplicate = PreprocessNode::CreateTable {
        table,
        columns: vec![column("a", "int", vec![]), column("A", "int", vec![])],
        constraints: Vec::new(),
        options: Vec::new(),
    };
    assert!(Preprocess(&duplicate, HashMap::new(), &[]).is_err());
    assert!(checkTableEngine("InnoDB").is_ok());
    assert!(checkTableEngine("unknown").is_err());
}

#[test]
/// RENAME TABLE 语法检查不能只验证第一组旧/新表名。
fn rename_tables_checks_every_pair() {
    let table_name = |schema: &str, name: &str| TableName {
        schema: schema.to_owned(),
        name: name.to_owned(),
        ..Default::default()
    };
    let valid_first = (table_name("test", "first"), table_name("test", "first_tmp"));
    let invalid_second = (table_name("test", "second"), table_name("test", ""));
    let node = PreprocessNode::RenameTables(vec![valid_first, invalid_second]);
    assert!(Preprocess(&node, HashMap::new(), &[]).is_err());
}

#[test]
/// 别名冲突、擦除末尾分号、以及非 FOR UPDATE 时注入 Limit 的行为对齐 Go。
fn aliases_semicolons_and_select_limit_match_go_boundaries() {
    let mut aliases = HashMap::new();
    let tables = vec![
        TableName {
            name: "t1".to_owned(),
            alias: "x".to_owned(),
            ..Default::default()
        },
        TableName {
            name: "t2".to_owned(),
            alias: "X".to_owned(),
            ..Default::default()
        },
    ];
    assert!(isTableAliasDuplicate(&tables, &mut aliases).is_err());
    assert_eq!(EraseLastSemicolonInSQL(" select 1;  "), " select 1;  ");

    let select = Statement::Select {
        plan: PlanNode::new(PlanKind::Projection),
        for_update: false,
    };
    // 非 for_update 时应包一层 Limit。
    let Statement::Select { plan, .. } = TryAddExtraLimit(&select, 10, false) else {
        panic!("expected select");
    };
    assert_eq!(plan.kind, PlanKind::Limit);
    assert_eq!(plan.count, 10);
    // for_update 场景不注入额外 Limit。
    let Statement::Select { plan, .. } = TryAddExtraLimit(&select, 10, true) else {
        panic!("expected select");
    };
    assert_eq!(plan.kind, PlanKind::Projection);
}

#[test]
fn validator_matches_go_edge_semantics() {
    // Go only removes a semicolon when it is the final byte; it never trims whitespace.
    assert_eq!(EraseLastSemicolonInSQL("select 1;"), "select 1");
    assert_eq!(EraseLastSemicolonInSQL("select 1;  "), "select 1;  ");

    // TiDB accepts the complete MySQL-compatible engine-name set during preprocessing.
    assert!(checkTableEngine("MyISAM").is_ok());
    assert!(checkTableEngine("BLACKHOLE").is_ok());
    assert_eq!(
        bindableStmtType(&Statement::Ddl {
            kind: "create table".into(),
            table: None,
        }),
        0
    );

    // Go permits FLOAT/DOUBLE AUTO_INCREMENT and a NULL default after AUTO_INCREMENT.
    let float_auto = column(
        "id",
        "double",
        vec![
            ColumnOption::AutoIncrement,
            ColumnOption::Default("null".into()),
        ],
    );
    assert!(checkAutoIncrementOp(&float_auto, 0).expect("Go-compatible auto increment"));

    // A virtual generated column cannot be a primary key; a stored one can.
    let virtual_primary = column(
        "g",
        "int",
        vec![ColumnOption::Generated, ColumnOption::PrimaryKey],
    );
    assert!(checkColumn(&virtual_primary).is_err());
    let mut stored_primary = virtual_primary;
    stored_primary.stored = true;
    assert!(checkColumn(&stored_primary).is_ok());

    let vector_expr = [IndexPart {
        column: String::new(),
        length: None,
        expression: Some("vec_cosine_distance(v)".into()),
    }];
    assert!(
        checkIndexOptions(
            true,
            &IndexOption {
                index_type: "vector".into(),
                ..Default::default()
            }
        )
        .is_ok()
    );
    assert!(
        checkIndexSpecs(
            &IndexOption {
                index_type: "vector".into(),
                ..Default::default()
            },
            &vector_expr,
        )
        .is_ok()
    );
    assert!(
        checkIndexOptions(
            false,
            &IndexOption {
                index_type: "vector".into(),
                ..Default::default()
            }
        )
        .is_err()
    );
}

#[test]
fn readonly_user_variables_are_foldable_in_read_only_dml_expressions() {
    for statement_type in [TypeSelect, TypeUpdate, TypeInsert, TypeDelete] {
        let mut processor = preprocessor {
            stmtTp: statement_type,
            ..Default::default()
        };

        processor.Enter(&PreprocessNode::UserVariable {
            name: "ID".into(),
            assigned: false,
        });

        assert!(
            processor.varsReadonly.contains("id"),
            "statement type {statement_type} must expose a read-only variable for constant folding"
        );
    }
}

#[test]
fn assignments_keep_user_variables_mutable_for_the_entire_dml_statement() {
    for statement_type in [TypeUpdate, TypeInsert, TypeDelete] {
        let mut processor = preprocessor {
            stmtTp: statement_type,
            ..Default::default()
        };

        for (name, assigned) in [("id", false), ("ID", true), ("Id", false)] {
            processor.Enter(&PreprocessNode::UserVariable {
                name: name.into(),
                assigned,
            });
        }

        assert!(processor.varsMutable.contains("id"));
        assert!(
            !processor.varsReadonly.contains("id"),
            "statement type {statement_type} must not fold a variable assigned in the same statement"
        );
    }
}

#[test]
fn test_try_lockmdl_and_update_schema_if_necessary_commit_7aa6d52() {
    use crate::preprocess::implicit_mlog_mdl;
    use model_dependency::{MaterializedViewBaseInfo, StateDeleteOnly, StatePublic, TableInfo};

    let mut table = TableInfo {
        State: StatePublic,
        ..Default::default()
    };
    assert_eq!(implicit_mlog_mdl(&table, false, false), None);
    table.MaterializedViewBase = Some(MaterializedViewBaseInfo::default());
    assert_eq!(implicit_mlog_mdl(&table, false, false), None);
    table.MaterializedViewBase.as_mut().unwrap().MLogID = 42;
    assert_eq!(implicit_mlog_mdl(&table, false, false), Some(42));
    assert_eq!(implicit_mlog_mdl(&table, true, false), None);
    assert_eq!(implicit_mlog_mdl(&table, false, true), None);
    table.State = StateDeleteOnly;
    assert_eq!(implicit_mlog_mdl(&table, false, false), None);
}

#[test]
fn sql_calc_found_rows_placement_and_repeatability() {
    let parse = |sql: &str| {
        parser_dependency::Parser::with_dialect(crate::ast::SqlDialect::MySQL)
            .ParseOneStmt(sql, "", "")
            .unwrap()
    };
    for (sql, code) in [
        ("select (select SQL_CALC_FOUND_ROWS 1)", 1234),
        ("select 1 union all select SQL_CALC_FOUND_ROWS 2", 1234),
        ("select * from (select SQL_CALC_FOUND_ROWS 1 as a) s", 1234),
        (
            "with c as (select SQL_CALC_FOUND_ROWS 1 as a) select * from c",
            1234,
        ),
        ("select SQL_CALC_FOUND_ROWS 1 union all select 2", 1235),
        ("insert into t select SQL_CALC_FOUND_ROWS 1", 1235),
        ("create view v as select SQL_CALC_FOUND_ROWS 1", 1235),
        ("select SQL_CALC_FOUND_ROWS * from t for update", 1235),
        ("select SQL_CALC_FOUND_ROWS rand()", 1235),
        (
            "select SQL_CALC_FOUND_ROWS 1 order by (select rand())",
            1235,
        ),
        ("select SQL_CALC_FOUND_ROWS @x:=1", 1235),
        ("select SQL_CALC_FOUND_ROWS last_insert_id(1)", 1235),
        ("select SQL_CALC_FOUND_ROWS row_number() over ()", 1235),
    ] {
        let err = crate::calc_found_rows::CheckSQLCalcFoundRows(parse(sql).as_ref()).unwrap_err();
        assert!(
            err.to_string().contains(&format!(":{code}]")),
            "{sql}: {err}"
        );
    }
    for sql in [
        "select SQL_CALC_FOUND_ROWS 1 order by rand()",
        "explain select SQL_CALC_FOUND_ROWS last_insert_id()",
        "select rand()",
    ] {
        crate::calc_found_rows::CheckSQLCalcFoundRows(parse(sql).as_ref()).unwrap();
    }
    let view = parse("select SQL_CALC_FOUND_ROWS 1 order by rand()");
    assert!(crate::calc_found_rows::CheckFoundRowsView(view.as_ref()).is_err());
    let locked = parse("select SQL_CALC_FOUND_ROWS * from t for update of missing_t");
    let err = crate::preprocess::CheckSelectLockTargets(
        locked.as_ref(),
        "test",
        |_, _| None,
        false,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("missing_t"));
}

#[test]
fn test_should_calc_found_rows_commit_17da27f() {
    use crate::calc_found_rows::{check_view, preprocess, revalidate, should_calc_found_rows};
    let parse = |sql: &str| {
        parser_dependency::Parser::with_dialect(crate::ast::SqlDialect::MySQL)
            .ParseOneStmt(sql, "", "")
            .unwrap()
    };
    let vars = variable_dependency::session::SessionVars::default();
    let sc = &vars.StmtCtx;
    let native = parse("select SQL_CALC_FOUND_ROWS 1 order by rand() limit 1");
    let select = native
        .as_any()
        .downcast_ref::<crate::ast::SelectStmt>()
        .unwrap();
    let view = parse("select SQL_CALC_FOUND_ROWS 1 order by rand()");
    for mode in ["ON", "WARN", "OFF"] {
        vars.SetHintSystemVarWithOldState("tidb_enable_noop_functions", mode)
            .unwrap();
        sc.SetIgnoreCalcFoundRows(false);
        sc.SetWarnings(Vec::new());
        preprocess(Some(&vars), native.as_ref()).unwrap();
        assert!(should_calc_found_rows(&vars, select));
        assert!(sc.GetWarnings().is_empty());
        let baseline = sc.SaveLogicalPlanBuildState();
        for _ in 0..2 {
            sc.RestoreLogicalPlanBuildState(&baseline);
            assert!(should_calc_found_rows(&vars, select));
            for _ in 0..2 {
                assert_eq!(
                    check_view(Some(&vars), view.as_ref()).is_err(),
                    mode == "OFF"
                );
            }
            assert_eq!(should_calc_found_rows(&vars, select), mode == "OFF");
            assert_eq!(sc.GetWarnings().len(), usize::from(mode == "WARN"));
        }
        for sql in [
            "select SQL_CALC_FOUND_ROWS 1 union all select 2",
            "select SQL_CALC_FOUND_ROWS 1 for update",
            "select SQL_CALC_FOUND_ROWS row_number() over ()",
            "insert into t select SQL_CALC_FOUND_ROWS 1",
            "create view v as select SQL_CALC_FOUND_ROWS 1",
            "select SQL_CALC_FOUND_ROWS @x:=1",
            "select SQL_CALC_FOUND_ROWS nextval(seq)",
        ] {
            sc.RestoreLogicalPlanBuildState(&baseline);
            let stmt = parse(sql);
            assert_eq!(
                preprocess(Some(&vars), stmt.as_ref()).is_err(),
                mode == "OFF",
                "{sql}"
            );
            assert_eq!(
                revalidate(&vars, stmt.as_ref()).is_err(),
                mode == "OFF",
                "{sql}"
            );
            assert_eq!(sc.IgnoreCalcFoundRows(), mode != "OFF");
            assert_eq!(sc.GetWarnings().len(), usize::from(mode == "WARN"));
        }
        for sql in [
            "select (select SQL_CALC_FOUND_ROWS 1)",
            "select 1 union all select SQL_CALC_FOUND_ROWS 2",
        ] {
            let err = preprocess(Some(&vars), parse(sql).as_ref()).unwrap_err();
            assert!(err.to_string().contains(":1234]"), "{err}");
        }
    }
}

#[test]
fn TestValidatorGeometry() {
    let index = "[ddl:8200]SPATIAL index is not supported";
    let cast = "[planner:1235]This version of TiDB doesn't yet support 'spatial type casts'";
    for (sql, expected) in [
        (
            "CREATE TABLE t(g POINT NOT NULL SRID 4326, SPATIAL KEY sk (g))",
            index,
        ),
        (
            "CREATE TABLE t(g GEOMETRY NOT NULL, SPATIAL INDEX (g))",
            index,
        ),
        ("CREATE TABLE t(g GEOMETRY NOT NULL, SPATIAL (g))", index),
        ("ALTER TABLE t ADD SPATIAL INDEX ai (g)", index),
        (
            "SELECT CAST(0x00000000010100000000000000000000000000000000000000 AS POINT)",
            cast,
        ),
        ("SELECT CONVERT(0x00, MULTIPOLYGON)", cast),
        ("SELECT CAST('[]' AS POINT ARRAY)", cast),
        ("SELECT JSON_SUM_CRC32('[]' AS POINT ARRAY)", cast),
        ("CREATE SPATIAL INDEX sk ON t (a)", index),
        ("SELECT CAST(1 AS SIGNED)", ""),
        ("CREATE TABLE t (a POINT SRID 0)", ""),
    ] {
        let stmt = parser_dependency::New().ParseOneStmt(sql, "", "").unwrap();
        let result = crate::preprocess::CheckSelectLockTargets(
            stmt.as_ref(),
            "test",
            |_, _| None,
            false,
            false,
        );
        assert_eq!(
            result.err().map(|e| e.to_string()).unwrap_or_default(),
            expected,
            "{sql}"
        );
    }
}

#[test]
fn TestValidatorCommitTS() {
    for (sql, write) in [
        ("SELECT _tidb_commit_ts FROM t WHERE a = 1", false),
        ("SELECT a FROM t WHERE _tidb_commit_ts > 0", false),
        (
            "SELECT _tidb_commit_ts FROM t UNION ALL SELECT _tidb_commit_ts FROM t",
            false,
        ),
        ("UPDATE t SET a = a + 1 WHERE _tidb_commit_ts > 0", false),
        ("UPDATE t SET a = (_tidb_commit_ts > 0)", false),
        ("INSERT INTO t (a) SELECT _tidb_commit_ts FROM t", false),
        ("DELETE FROM t WHERE _tidb_commit_ts > 0", false),
        (
            "DELETE FROM t WHERE _tidb_commit_ts > 0 AND _tidb_commit_ts <= 1 LIMIT 1",
            false,
        ),
        ("UPDATE t SET t._tidb_commit_ts = 1", true),
        ("UPDATE t SET _tidb_commit_ts = 1", true),
        ("INSERT INTO t (_TIDB_COMMIT_TS) VALUES (1)", true),
        ("INSERT INTO t (_tidb_commit_ts) SELECT a FROM t", true),
        ("INSERT INTO t SET _tidb_commit_ts = 1", true),
        (
            "INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE _tidb_commit_ts = 1",
            true,
        ),
    ] {
        let stmt = parser_dependency::New().ParseOneStmt(sql, "", "").unwrap();
        let result = crate::preprocess::CheckSelectLockTargets(
            stmt.as_ref(),
            "test",
            |_, _| None,
            false,
            false,
        );
        if write {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains(":1815]")
                    && err.contains(
                        "Usage of column name '_tidb_commit_ts' is not supported for now"
                    ),
                "{sql}: {err}"
            );
        } else {
            assert!(result.is_ok(), "{sql}: {result:?}");
        }
    }
}

#[test]
fn TestValidatorTableSampleRegions() {
    let options = "[expression:8128]Invalid TABLESAMPLE: REGIONS sampling does not support sample size or REPEATABLE";
    let method = "[expression:8128]Invalid TABLESAMPLE: Only supports REGIONS sampling method";
    for (clause, expected) in [
        ("regions()", None),
        ("regions(0 rows)", Some(options)),
        ("regions(0 percent)", Some(options)),
        ("regions(100 percent)", Some(options)),
        ("regions(1)", Some(options)),
        ("regions() repeatable (0)", Some(options)),
        ("regions(1 rows) repeatable (1)", Some(options)),
        ("regions(? rows)", Some(options)),
        ("regions() repeatable (?)", Some(options)),
        ("bernoulli()", Some(method)),
        ("bernoulli(10 rows)", Some(method)),
        ("bernoulli(23 percent) repeatable (23)", Some(method)),
        ("system() repeatable (10)", Some(method)),
    ] {
        let sql = format!("select * from t tablesample {clause};");
        let stmt = parser_dependency::New().ParseOneStmt(&sql, "", "").unwrap();
        let result = crate::preprocess::CheckSelectLockTargets(
            stmt.as_ref(),
            "test",
            |_, _| None,
            false,
            false,
        );
        assert_eq!(result.err().map(|e| e.to_string()).as_deref(), expected, "{sql}");
    }
}

#[test]
fn test_try_lockmdl_and_update_schema_if_necessary_commit_fd41804() {
    use crate::preprocess::{is_ddl_system_table, skip_internal_read_mdl};
    for table in [
        "tidb_ddl_job",
        "tidb_ddl_history",
        "tidb_ddl_reorg",
        "tidb_mdl_info",
        "tidb_ddl_notifier",
    ] {
        assert!(is_ddl_system_table("mysql", table));
        assert!(!is_ddl_system_table("test", table));
    }
    assert!(!is_ddl_system_table("mysql", "tidb_import_jobs"));
    assert!(skip_internal_read_mdl(true, false, false, false));
    assert!(!skip_internal_read_mdl(false, false, false, false));
    assert!(!skip_internal_read_mdl(true, true, false, false));
    assert!(!skip_internal_read_mdl(true, false, true, false));
    assert!(!skip_internal_read_mdl(true, false, false, true));
}
