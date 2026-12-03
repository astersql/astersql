// Copyright 2026 AsterSQL.

use crate::logical_plan_builder::{
    BoundKind, ByItem, FrameBound, WindowFrame, WindowSpec, compareItems, getAllByItems,
    mergeWindowSpec, specEqual, windowFuncs,
};
use crate::task::Expression;
use expression_dependency as expression;

#[test]
fn test_check_col_func_depend_commit_3045c5a() {
    use crate::ast::{NewCIStr, SelectStmt};
    use crate::logical_plan_builder::ungrouped_table_column;
    use expression::model::{ColumnInfo, IndexColumn, IndexInfo, StatePublic, TableInfo};

    let table = TableInfo {
        Columns: ["domain", "payload"]
            .into_iter()
            .enumerate()
            .map(|(offset, name)| {
                let mut column = ColumnInfo::New(offset as i64 + 1, NewCIStr(name));
                column.Offset = offset as isize;
                column.State = StatePublic;
                column.AddFlag(expression::mysql::NotNullFlag);
                column
            })
            .collect(),
        Indices: vec![IndexInfo {
            Unique: true,
            State: StatePublic,
            ConditionExprString: "payload = 1".to_owned(),
            Columns: vec![IndexColumn {
                Name: NewCIStr("domain"),
                Offset: 0,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let stmt = parser_dependency::Parser::default()
        .ParseOneStmt(
            "select p.domain, p.payload from t as p group by p.domain",
            "",
            "",
        )
        .unwrap();
    let select = stmt.as_any().downcast_ref::<SelectStmt>().unwrap();
    for use_new_fd in [false, true] {
        assert_eq!(
            ungrouped_table_column(select, &table, use_new_fd),
            Some((2, "p.payload".to_owned()))
        );
    }

    let mut table = table;
    let mut regular = table.Indices[0].clone();
    regular.ConditionExprString.clear();
    table.Indices.push(regular);
    for use_new_fd in [false, true] {
        assert_eq!(ungrouped_table_column(select, &table, use_new_fd), None);
    }
    table.Indices[1].State = expression::model::StateWriteOnly;
    assert_eq!(ungrouped_table_column(select, &table, false), None);
    assert_eq!(
        ungrouped_table_column(select, &table, true),
        Some((2, "p.payload".to_owned()))
    );
}

fn window(name: &str) -> WindowSpec {
    WindowSpec {
        name: name.into(),
        reference: None,
        partition_by: Vec::new(),
        order_by: Vec::new(),
        frame: None,
    }
}

fn expr(name: &str, column: usize) -> Expression {
    Expression {
        name: name.into(),
        column: Some(column),
        ..Expression::default()
    }
}

#[test]
fn inherited_window_rejects_parent_frame_and_child_partition_like_go() {
    let mut framed_parent = window("parent");
    framed_parent.frame = Some(WindowFrame {
        rows: true,
        start: FrameBound {
            kind: BoundKind::UnboundedPreceding,
            value: None,
        },
        end: FrameBound {
            kind: BoundKind::CurrentRow,
            value: None,
        },
    });
    let mut child = window("child");
    assert!(mergeWindowSpec(&mut child, &framed_parent).is_err());

    let mut partitioned_child = window("child");
    partitioned_child.partition_by.push(expr("a", 0));
    assert!(mergeWindowSpec(&mut partitioned_child, &window("parent")).is_err());
}

#[test]
fn window_item_comparison_and_frames_match_go_restore_semantics() {
    let mut spec = window("w");
    spec.partition_by = vec![expr("b", 1), expr("b", 1)];
    spec.order_by = vec![ByItem {
        expr: expr("a", 0),
        desc: true,
    }];
    let items = getAllByItems(
        vec![ByItem {
            expr: expr("stale", 9),
            desc: false,
        }],
        &spec,
    );
    assert_eq!(items.len(), 3, "Go preserves duplicate window keys");
    assert_eq!(
        items
            .iter()
            .map(|item| item.expr.name.as_str())
            .collect::<Vec<_>>(),
        vec!["b", "b", "a"],
        "Go resets the scratch buffer and preserves item order",
    );
    assert!(compareItems(
        &[ByItem {
            expr: expr("a", 0),
            desc: false,
        }],
        &[ByItem {
            expr: expr("b", 1),
            desc: false,
        }],
    ));

    let mut other = spec.clone();
    other.frame = Some(WindowFrame {
        rows: true,
        start: FrameBound {
            kind: BoundKind::Preceding,
            value: Some(1),
        },
        end: FrameBound {
            kind: BoundKind::CurrentRow,
            value: None,
        },
    });
    assert!(!specEqual(&spec, &other));
    let mut different_frame = other.clone();
    different_frame.frame.as_mut().unwrap().start.value = Some(2);
    assert!(!specEqual(&other, &different_frame));

    let _public_shape = windowFuncs {
        spec,
        funcs: Vec::new(),
    };
}
#[test]
fn port_bb23c55235_materialized_view_memtable_extractor_routing() {
    use crate::logical_plan_builder::{
        MaterializedViewMemTableExtractorKind, materializedViewMemTableExtractorKind,
    };

    assert_eq!(
        materializedViewMemTableExtractorKind("tidb_mviews"),
        Some(MaterializedViewMemTableExtractorKind::MViews)
    );
    assert_eq!(
        materializedViewMemTableExtractorKind("TIDB_MLOGS"),
        Some(MaterializedViewMemTableExtractorKind::MLogs)
    );
    assert_eq!(
        materializedViewMemTableExtractorKind("tidb_table_mview_dependencies"),
        Some(MaterializedViewMemTableExtractorKind::Dependencies)
    );
    assert_eq!(materializedViewMemTableExtractorKind("tables"), None);
}
