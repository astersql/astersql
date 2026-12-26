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

// `hint` 核心逻辑第二组单测：匹配、语句级 hint、还原与 ParsePlanHints。
//
// 对齐 Go 行为：表名匹配只标记等价项、语句 hint 取最后有效值与 clone 语义、
// 索引/分区还原文案、QB offset 转换，以及未匹配警告顺序与去重。

use super::*;

/// 构造大小写不敏感标识符（CIStr）。
fn ci(value: &str) -> ast::CIStr {
    ast::NewCIStr(value)
}

/// 构造带库名/表名/SelectOffset 的 HintedTable。
fn hinted_table(db: &str, table: &str, offset: i32) -> HintedTable {
    HintedTable {
        DBName: ci(db),
        TblName: ci(table),
        SelectOffset: offset,
        ..Default::default()
    }
}

/// 构造只含单表的 TableOptimizerHint。
fn table_hint(name: &str, table: &str) -> ast::TableOptimizerHint {
    ast::TableOptimizerHint {
        HintName: ci(name),
        Tables: vec![ast::HintTable {
            TableName: ci(table),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// 测试用 set_var 放行回调：一律允许。
fn allow_set_var(_name: String, _hint: String) -> (bool, Option<errors::Error>) {
    (true, None)
}

/// 不应被调用的 hypo index 检查器；调用则 panic。
fn unused_hypo_checker(
    _db: ast::CIStr,
    _table: ast::CIStr,
    _column: ast::CIStr,
) -> (i32, Option<errors::Error>) {
    panic!("hypo checker must not be called")
}

/// 收集 hint 警告文本的测试桩。
#[derive(Default)]
struct Warnings {
    text: Vec<String>,
}

impl hintWarnHandler for Warnings {
    fn SetHintWarning(&mut self, warn: String) {
        self.text.push(warn);
    }

    fn SetHintWarningFromError(&mut self, err: &dyn std::error::Error) {
        self.text.push(err.to_string());
    }
}

/// IfPreferMergeJoin 仅匹配库表名等价且 offset 相同的项，并置 Matched。
#[test]
fn hint_2_matching_marks_only_go_equivalent_entries() {
    let mut plan = PlanHints {
        SortMergeJoin: vec![
            hinted_table("*", "Orders", 2),
            hinted_table("db", "Other", 2),
        ],
        ..Default::default()
    };

    assert!(plan.IfPreferMergeJoin(vec![hinted_table("sales", "orders", 2)]));
    assert!(plan.SortMergeJoin[0].Matched);
    assert!(!plan.SortMergeJoin[1].Matched);
    assert!(!plan.IfPreferMergeJoin(vec![hinted_table("sales", "orders", 3)]));
}

/// ParseStmtHints：重复定义取最后生效值、offset 列表与 Clone 清空 hypo indexes。
#[test]
fn hint_2_statement_hints_keep_last_values_offsets_and_clone_semantics() {
    let make_data_hint = |name: &str, data: ast::HintData| ast::TableOptimizerHint {
        HintName: ci(name),
        HintData: data,
        ..Default::default()
    };
    let hints = vec![
        make_data_hint(HintMemoryQuota, ast::HintData::Signed(5)),
        make_data_hint(HintMemoryQuota, ast::HintData::Signed(0)),
        make_data_hint(
            "set_var",
            ast::HintData::SetVar(ast::HintSetVar {
                VarName: "x".into(),
                Value: "1".into(),
            }),
        ),
        make_data_hint(
            "set_var",
            ast::HintData::SetVar(ast::HintSetVar {
                VarName: "x".into(),
                Value: "2".into(),
            }),
        ),
        make_data_hint(HintMaxExecutionTime, ast::HintData::Unsigned(9)),
        make_data_hint("nth_plan", ast::HintData::Signed(0)),
        make_data_hint("resource_group", ast::HintData::Name("rg1".into())),
    ];

    let (mut statement, offsets, warnings) =
        ParseStmtHints(hints, allow_set_var, unused_hypo_checker, "db".into(), 1);
    assert_eq!(statement.MemQuotaQuery, 0);
    assert_eq!(statement.MaxExecutionTime, 9);
    assert_eq!(statement.ResourceGroup, "rg1");
    assert_eq!(statement.ForceNthPlan, -1);
    assert_eq!(statement.SetVars.get("x").map(String::as_str), Some("1"));
    assert_eq!(offsets, vec![1, 2, 4, 6]);
    assert_eq!(warnings.len(), 4);
    assert_eq!(
        warnings[1].to_string(),
        "MEMORY_QUOTA() is defined more than once, only the last definition takes effect: MEMORY_QUOTA(0)"
    );

    statement.addHypoIndex("db".into(), "t".into(), "idx".into(), Default::default());
    let cloned = statement.Clone();
    assert!(cloned.HintedHypoIndexes.is_empty());
    assert_eq!(cloned.SetVars, statement.SetVars);
    assert_eq!(cloned.OriginalTableHints, statement.OriginalTableHints);
}

/// HintedIndex 匹配、pushdown 标记与 Restore2IndexHint 文案对齐 Go。
#[test]
fn hint_2_index_metadata_and_restore_match_go_text() {
    let index = HintedIndex {
        DBName: ci("Sales"),
        TblName: ci("Orders"),
        Partitions: vec![ci("P0")],
        IndexHint: Some(ast::IndexHint {
            IndexNames: vec![ci("Idx_A"), ci("Idx_B")],
            HintType: ast::HintUse,
            HintScope: ast::HintForScan,
        }),
        PushDownLookUp: true,
        ..Default::default()
    };

    assert!(index.Match(ci("sales"), ci("orders")));
    assert!(index.ShouldPushDownIndexLookUp());
    assert_eq!(index.HintTypeString(), HintIndexLookUpPushDown);
    assert_eq!(index.IndexString(), "Sales.Orders, idx_a, idx_b");
    assert_eq!(
        Restore2IndexHint(HintUseIndex, index),
        "/*+ USE_INDEX(orders PARTITION(p0) idx_a, idx_b) */"
    );
}

/// 表/Join/Storage hint 还原时分区列表空格与大小写对齐 Go。
#[test]
fn hint_2_restore_helpers_preserve_partition_spacing() {
    let tables = vec![
        HintedTable {
            TblName: ci("T1"),
            Partitions: vec![ci("P0"), ci("P1")],
            ..Default::default()
        },
        hinted_table("db", "T2", 0),
    ];

    assert_eq!(
        restore2TableHint(tables.clone()),
        "t1 PARTITION(p0, p1), t2"
    );
    assert_eq!(
        Restore2JoinHint(HintSMJ, tables.clone()),
        "/*+ MERGE_JOIN(t1 PARTITION(p0, p1), t2) */"
    );
    assert_eq!(Restore2JoinHint(HintSMJ, vec![]), "MERGE_JOIN");
    assert_eq!(
        Restore2StorageHint(vec![tables[0].clone()], vec![tables[1].clone()]),
        "/*+ READ_FROM_STORAGE(tiflash[t1 PARTITION(p0, p1)], tikv[t2]) */"
    );
}

/// tableNames2HintTableInfo：按 QB 名解析 SelectOffset；Join hint 拒绝分区列表。
#[test]
fn hint_2_table_conversion_uses_qb_offset_and_rejects_join_partitions() {
    let mut processor = QBHintHandler::default();
    processor.QBNameToSelOffset.insert("named".into(), 7);
    let mut warnings = Warnings::default();
    let table = ast::HintTable {
        TableName: ci("T"),
        QBName: ci("named"),
        ..Default::default()
    };

    let converted = tableNames2HintTableInfo(
        "CurrentDB",
        HintUseIndex,
        vec![table.clone()],
        &processor,
        3,
        &mut warnings,
    );
    assert_eq!(converted[0].DBName.L, "currentdb");
    assert_eq!(converted[0].SelectOffset, 7);

    let mut partitioned = table;
    partitioned.PartitionList = vec![ci("p0")];
    assert!(
        tableNames2HintTableInfo(
            "CurrentDB",
            HintSMJ,
            vec![partitioned],
            &processor,
            3,
            &mut warnings,
        )
        .is_empty()
    );
    assert_eq!(warnings.text.len(), 1);
    assert!(warnings.text[0].contains("Optimizer Hint /*+ MERGE_JOIN(t PARTITION(p0)) */"));
}

/// ParsePlanHints 按类型路由到 PlanHints 各字段，并设置子查询相关 flags。
#[test]
fn hint_2_parse_plan_hints_routes_and_flags_without_duplication() {
    let mut use_index = table_hint(HintUseIndex, "Orders");
    use_index.Indexes = vec![ci("PRIMARY")];
    let mut tiflash = table_hint(HintReadFromStorage, "Orders");
    tiflash.HintData = ast::HintData::CIStr(ci(HintTiFlash));
    let hints = vec![
        table_hint(HintSMJ, "Orders"),
        use_index,
        tiflash,
        ast::TableOptimizerHint {
            HintName: ci(HintHashAgg),
            ..Default::default()
        },
        ast::TableOptimizerHint {
            HintName: ci(HintLimitToCop),
            ..Default::default()
        },
        ast::TableOptimizerHint {
            HintName: ci(HintSemiJoinRewrite),
            ..Default::default()
        },
    ];
    let mut processor = QBHintHandler::default();
    let mut warnings = Warnings::default();

    let (plan, flags) = ParsePlanHints(
        hints,
        1,
        "Sales".into(),
        &mut processor,
        false,
        true,
        false,
        false,
        &mut warnings,
    )
    .unwrap();

    assert_eq!(plan.SortMergeJoin.len(), 1);
    assert_eq!(plan.IndexHintList.len(), 1);
    assert_eq!(plan.TiFlashTables.len(), 1);
    assert_eq!(plan.PreferAggType, PreferHashAgg);
    assert!(plan.PreferLimitToCop);
    assert_eq!(flags, HintFlagSemiJoinRewrite);
    assert!(warnings.text.is_empty());
}

/// ParsePlanHints 警告边界：缺表名、NO_DECORRELATE 不适用、leading 至多一个。
#[test]
fn hint_2_parse_plan_hints_keeps_go_warning_boundaries() {
    let hints = vec![
        ast::TableOptimizerHint {
            HintName: ci(HintSMJ),
            ..Default::default()
        },
        table_hint(HintLeading, "t1"),
        table_hint(HintLeading, "t2"),
        ast::TableOptimizerHint {
            HintName: ci(HintNoDecorrelate),
            ..Default::default()
        },
    ];
    let mut processor = QBHintHandler::default();
    let mut warnings = Warnings::default();

    let (plan, flags) = ParsePlanHints(
        hints,
        1,
        "db".into(),
        &mut processor,
        false,
        false,
        false,
        true,
        &mut warnings,
    )
    .unwrap();

    assert!(plan.LeadingJoinOrder.is_empty());
    assert_eq!(flags, 0);
    assert_eq!(warnings.text.len(), 3);
    assert!(warnings.text[0].contains("Please specify the table names"));
    assert!(warnings.text[1].contains("NO_DECORRELATE() is inapplicable"));
    assert!(warnings.text[2].contains("one leading hint at most"));
}

/// CollectUnmatchedHintWarnings 文案与顺序（含 READ_FROM_STORAGE 合并）对齐 Go。
#[test]
fn hint_2_unmatched_warning_order_matches_go() {
    let plan = PlanHints {
        SortMergeJoin: vec![hinted_table("db", "T1", 0)],
        TiFlashTables: vec![hinted_table("db", "T2", 0)],
        TiKVTables: vec![HintedTable {
            Matched: true,
            ..hinted_table("db", "T3", 0)
        }],
        ..Default::default()
    };

    assert_eq!(
        CollectUnmatchedHintWarnings(&plan),
        vec![
            "There are no matching table names for (T1) in optimizer hint /*+ MERGE_JOIN(t1) */ or /*+ TIDB_SMJ(t1) */. Maybe you can use the table alias name",
            "There are no matching table names for (T2) in optimizer hint /*+ READ_FROM_STORAGE(tiflash[t2], tikv[t3]) */. Maybe you can use the table alias name",
        ]
    );
}

/// RemoveDuplicatedHints 按还原文本去重，保留首次出现。
#[test]
fn hint_2_remove_duplicates_keeps_first_restored_hint() {
    let first = table_hint(HintHJ, "T");
    let duplicate = first.clone();
    let second = table_hint(HintSMJ, "T");
    let result = RemoveDuplicatedHints(vec![first.clone(), duplicate, second.clone()]);

    assert_eq!(result, vec![first, second]);
}

#[test]
fn port_e2f259adf7_plan_hint_recognized_before_binding() {
    let mut h = table_hint("tiflash_lm_filter", "t");
    h.Indexes = vec![ci("A"), ci("b")];
    let mut processor = QBHintHandler::default();
    let mut warnings = Warnings::default();
    let (plan, _) = ParsePlanHints(
        vec![h],
        1,
        "test".into(),
        &mut processor,
        false,
        false,
        false,
        true,
        &mut warnings,
    )
    .unwrap();
    assert!(warnings.text.is_empty());
    assert_eq!(
        CollectUnmatchedHintWarnings(&plan),
        ["tiflash_lm_filter(test.t, a, b) is inapplicable, check whether the table(test.t) exists"]
    );
}

#[test]
fn port_e2f259adf7_column_hint_match_restore_and_empty_arguments() {
    let column = HintedColumn {
        DBName: ci("*"),
        TblName: ci("Orders"),
        SelectOffset: 2,
        Columns: vec![ci("A"), ci("b")],
        Matched: false,
    };
    assert!(column.Match(&hinted_table("sales", "orders", 2)));
    assert!(!column.Match(&hinted_table("sales", "orders", 1)));
    assert!(!column.Match(&hinted_table("sales", "alias", 2)));
    assert_eq!(column.ColumnString(), "*.Orders, a, b");
    let mut processor = QBHintHandler::default();
    let mut warnings = Warnings::default();
    let (_, _) = ParsePlanHints(
        vec![
            table_hint(HintTiFlashLMFilter, "t"),
            ast::TableOptimizerHint {
                HintName: ci(HintTiFlashLMFilter),
                ..Default::default()
            },
        ],
        1,
        "test".into(),
        &mut processor,
        false,
        false,
        false,
        true,
        &mut warnings,
    )
    .unwrap();
    assert_eq!(warnings.text.len(), 2);
    assert!(warnings.text[0].contains("please specify at least one column name"));
    assert!(warnings.text[1].contains("Please specify the table names"));
    let mut h = table_hint(HintTiFlashLMFilter, "t");
    h.Indexes = vec![ci("a"), ci("b")];
    h.QBName = ci("sel_1");
    assert_eq!(
        RestoreTableOptimizerHint(&h),
        "tiflash_lm_filter(@`sel_1` `t`, `a`, `b`)"
    );
}

#[test]
fn port_e2f259adf7_table_qb_overrides_hint_qb_and_database_defaults() {
    let mut processor = QBHintHandler::default();
    processor.QBNameToSelOffset.insert("outer".into(), 2);
    processor.QBNameToSelOffset.insert("inner".into(), 3);
    let mut hint = table_hint(HintTiFlashLMFilter, "T");
    hint.Indexes = vec![ci("A")];
    hint.QBName = ci("outer");
    hint.Tables[0].QBName = ci("inner");
    let mut warnings = Warnings::default();
    let (plan, _) = ParsePlanHints(
        vec![hint],
        1,
        "Sales".into(),
        &mut processor,
        false,
        false,
        false,
        true,
        &mut warnings,
    )
    .unwrap();
    assert!(warnings.text.is_empty());
    assert_eq!(plan.TiFlashLMFilters[0].SelectOffset, 3);
    assert_eq!(plan.TiFlashLMFilters[0].DBName.O, "Sales");
    assert_eq!(plan.TiFlashLMFilters[0].TblName.O, "T");
}

#[test]
fn test_parse_plan_hints_commit_ae5be69() {
    let mut parser = parser::Parser::default();
    let sql = "select /*+ hash_join(t) use_index(t, ia) no_index_lookup_pushdown(t) \
               use_index_merge(t, ia) tiflash_lm_filter(t, a) */ * from db1.t join db2.t on db1.t.a = db2.t.a";
    for (sql, current_db, expected_db) in [
        (sql, "Db2", "Db2"),
        (sql, "test", "test"),
        (sql, "", ""),
        (
            "select /*+ hash_join(x) use_index(x, ia) no_index_lookup_pushdown(x) \
             use_index_merge(x, ia) tiflash_lm_filter(x, a) */ * from Db1.t x, db2.t",
            "",
            "Db1",
        ),
        (
            "select /*+ hash_join(x) use_index(x, ia) no_index_lookup_pushdown(x) \
             use_index_merge(x, ia) tiflash_lm_filter(x, a) */ * from Db1.t x, Db1.s x",
            "test",
            "Db1",
        ),
        (
            "select /*+ hash_join(x) use_index(x, ia) no_index_lookup_pushdown(x) \
             use_index_merge(x, ia) tiflash_lm_filter(x, a) */ * from Db1.t x, (select 1) x",
            "test",
            "test",
        ),
    ] {
        let statement = parser.ParseOneStmt(sql, "", "").unwrap();
        let mut processor = NewQBHintHandler(None);
        let statement = processor.Process(statement);
        let select = statement
            .as_any()
            .downcast_ref::<ast::SelectStmt>()
            .unwrap();
        let mut warnings = Warnings::default();
        let (plan, _) = ParsePlanHints(
            select.TableHints.clone(),
            select.QueryBlockOffset as i32,
            current_db.into(),
            &mut processor,
            false,
            false,
            false,
            true,
            &mut warnings,
        )
        .unwrap();
        for db in [
            &plan.HashJoin[0].DBName,
            &plan.IndexHintList[0].DBName,
            &plan.NoIndexLookUpPushDown[0].DBName,
            &plan.IndexMergeHintList[0].DBName,
            &plan.TiFlashLMFilters[0].DBName,
        ] {
            assert_eq!(db.O, expected_db, "{sql}, current database {current_db:?}");
        }
        assert!(warnings.text.is_empty(), "{sql}: {:?}", warnings.text);
    }

    let sql = "select /*+ qb_name(q_outer) use_index(@q_outer x@q_inner, ia) \
               hash_join(db3.x) */ * from db1.t x, \
               (select /*+ qb_name(q_inner) */ * from db2.t x) q";
    let (binding, _, warnings) = ParseHintsSet(&mut parser, sql, "", "", "test").unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let normalized = binding.Restore().unwrap();
    assert!(normalized.contains("`db2`.`x`"), "{normalized}");
    assert!(normalized.contains("`db3`.`x`"), "{normalized}");
}

#[test]
fn TestParseSkipScanHints() {
    let (hints, errors) = parser::ParseHint(
        "/*+ USE_INDEX(employee_salary, idx_use) IGNORE_INDEX(employee_salary, idx_ignore) SKIP_SCAN(employee_salary, idx_dept_salary) NO_SKIP_SCAN(employee_salary, idx_dept_salary) */",
        parser::mysql::SQLMode::default(),
        parser::Pos {
            Line: 1,
            Col: 0,
            Offset: 0,
        },
    );
    assert!(errors.is_empty(), "{errors:?}");
    let mut warnings = Warnings::default();
    let (plan, _) = ParsePlanHints(
        hints.into_iter().map(|hint| *hint).collect(),
        0,
        "test".into(),
        &mut NewQBHintHandler(None),
        false,
        false,
        false,
        false,
        &mut warnings,
    )
    .unwrap();
    assert!(warnings.text.is_empty());
    for list in [&plan.SkipScan, &plan.NoSkipScan] {
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].TblName.L, "employee_salary");
        let index = list[0].IndexHint.as_ref().unwrap();
        assert_eq!(index.IndexNames[0].L, "idx_dept_salary");
        assert_eq!(index.HintType, ast::HintUse);
        assert_eq!(index.HintScope, ast::HintForScan);
    }
    assert_eq!(
        CollectUnmatchedHintWarnings(&plan),
        [
            "use_index(test.employee_salary, idx_use) is inapplicable, check whether the table(test.employee_salary) exists",
            "ignore_index(test.employee_salary, idx_ignore) is inapplicable, check whether the table(test.employee_salary) exists",
            "skip_scan(test.employee_salary, idx_dept_salary) is inapplicable, check whether the table(test.employee_salary) exists",
            "no_skip_scan(test.employee_salary, idx_dept_salary) is inapplicable, check whether the table(test.employee_salary) exists",
        ]
    );
}

#[test]
fn skip_scan_preserves_qualified_table_and_partitions() {
    let (hints, errors) = parser::ParseHint(
        "/*+ NO_SKIP_SCAN(test.t1@sel_1 partition(p0) idx1) */",
        parser::mysql::SQLMode::default(),
        parser::Pos {
            Line: 1,
            Col: 0,
            Offset: 0,
        },
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        RestoreTableOptimizerHint(&hints[0]),
        "no_skip_scan(`test`.`t1`@`sel_1` partition(`p0`) `idx1`)"
    );
    let (mut plan, _) = ParsePlanHints(
        hints.into_iter().map(|hint| *hint).collect(),
        0,
        "other".into(),
        &mut NewQBHintHandler(None),
        false,
        false,
        false,
        false,
        &mut Warnings::default(),
    )
    .unwrap();
    assert_eq!(plan.NoSkipScan[0].DBName.L, "test");
    assert_eq!(plan.NoSkipScan[0].Partitions[0].L, "p0");
    plan.NoSkipScan[0].Matched = true;
    assert!(CollectUnmatchedHintWarnings(&plan).is_empty());
}
