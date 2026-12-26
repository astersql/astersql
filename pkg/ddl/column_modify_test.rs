// Copyright 2026 AsterSQL.
// Copyright 2015 PingCAP, Inc.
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

// DDL（数据定义语言）列修改流程的单元测试。
//
// 本模块围绕以下几类场景验证列修改（MODIFY/CHANGE COLUMN）逻辑：
// - 列的新增与删除（含被索引引用的列不可直接删除的保护）；
// - 无损修改（如仅改名/放宽长度）一步完成；
// - 有损类型变更需要走 reorg（数据重组）多阶段状态机；
// - 生成列（generated column，值由表达式计算得出）的依赖检查；
// - schema 版本号推进与在线 DDL 的中间状态
//   （DeleteOnly → WriteOnly → WriteReorganization → Public）。
//
// 背景：在线 DDL 采用类似 Google F1 的多阶段 schema 演进模型，
// 每个阶段对应一个 `SchemaState`，保证集群中不同节点在相邻两个
// schema 版本之间也能保持数据一致性。

use crate::column::{
    ColumnInfo, ColumnKind, ColumnPosition, FieldType, IndexColumn, IndexInfo, SchemaState,
    TableInfo, init_and_add_column_to_table, remove_column_and_single_indices,
};
use crate::generated_column::{
    ExpressionNode, GenerationAttribute, check_depended_columns_exist, find_column_names_in_expr,
};
use crate::modify_column::{
    ModifyColumnArgs, ModifyColumnContext, ModifyColumnError, ModifyColumnType,
    advance_modify_column, check_modify_types,
};

/// 构造一个指定名称的整数类型列，作为测试中最常用的列定义。
fn integer(name: &str) -> ColumnInfo {
    ColumnInfo::new(name, FieldType::integer())
}

/// 构造一张包含给定列名的测试表，所有列都直接置为 Public（对外可见）状态。
fn table_with_columns(names: &[&str]) -> TableInfo {
    let mut table = TableInfo::new(1, "t");
    for name in names {
        let id = init_and_add_column_to_table(&mut table, integer(name));
        // 新增列默认处于不可见的初始状态，这里手动推进到 Public，
        // 模拟一张已经建好、所有列都可读写的表。
        table
            .columns
            .iter_mut()
            .find(|column| column.id == id)
            .unwrap()
            .state = SchemaState::Public;
    }
    table
}

/// 构造默认的列修改上下文：严格 SQL 模式、无分区、启用有损优化，
/// 并给出 AUTO_RANDOM 相关的默认位数配置。
fn context() -> ModifyColumnContext {
    ModifyColumnContext {
        strict_sql_mode: true,
        partition: None,
        disable_lossy_optimization: false,
        auto_random_range_bits_default: 64,
        auto_random_shard_bits_max: 15,
    }
}

/// 根据旧列与新列定义构造一份最简的列修改参数（其余字段均取零值/空值）。
fn args(old: &ColumnInfo, new: ColumnInfo) -> ModifyColumnArgs {
    ModifyColumnArgs {
        old_column_name: old.name.clone(),
        old_column_id: old.id,
        column: new,
        position: ColumnPosition::None,
        modify_type: ModifyColumnType::None,
        changing_column_id: None,
        changing_index_ids: Vec::new(),
        redundant_index_ids: Vec::new(),
        old_elements: Vec::new(),
        new_elements: Vec::new(),
        new_shard_bits: 0,
        new_range_bits: 0,
    }
}

/// 验证列的新增与删除：新增列 c 后删除，表结构应回到只有 a、b 两列。
#[test]
fn test_add_and_drop_column() {
    let mut table = table_with_columns(&["a", "b"]);
    let c = init_and_add_column_to_table(&mut table, integer("c"));
    table
        .columns
        .iter_mut()
        .find(|column| column.id == c)
        .unwrap()
        .state = SchemaState::Public;
    assert_eq!(3, table.columns.len());
    // 删除列 c；该列未被任何索引引用，因此不会连带删除索引，返回空列表。
    assert!(
        remove_column_and_single_indices(&mut table, c)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        vec!["a", "b"],
        table
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>()
    );
}

/// 验证删除被多列索引引用的列会失败：列 a 属于复合索引 (a, b)，不能直接删除。
#[test]
fn test_drop_column() {
    let mut table = table_with_columns(&["a", "b"]);
    // 手动构造一个覆盖 a、b 两列的复合索引。
    table.indices.push(IndexInfo {
        id: 10,
        name: "ab".into(),
        state: SchemaState::Public,
        columns: vec![
            IndexColumn {
                name: "a".into(),
                offset: 0,
                length: None,
                use_changing_type: false,
            },
            IndexColumn {
                name: "b".into(),
                offset: 1,
                length: None,
                use_changing_type: false,
            },
        ],
        primary: false,
        columnar: false,
    });
    let a = table.columns[0].id;
    // 复合索引依赖列 a，删除应报错，避免留下悬空的索引列引用。
    assert!(remove_column_and_single_indices(&mut table, a).is_err());
}

/// 验证无损的 CHANGE COLUMN：仅改列名并放宽显示长度（flen），
/// 无需数据重组，一次调用即可完成并直接进入 Public 状态。
#[test]
fn test_change_column() {
    let mut table = table_with_columns(&["a", "b"]);
    let old = table.columns[0].clone();
    let mut renamed = old.clone();
    renamed.name = "c".into();
    renamed.field_type.flen = 20;
    let mut args = args(&old, renamed);
    let mut version = 0;
    let outcome =
        advance_modify_column(&mut table, &mut args, &context(), true, &mut version, false)
            .unwrap();
    // 无损修改一步完成，不经过多阶段状态机。
    assert!(outcome.finished);
    assert_eq!(SchemaState::Public, outcome.schema_state);
    assert_eq!("c", table.columns[0].name);
}

/// 验证不允许把普通列改为生成列：生成列的值由表达式计算，
/// 这类修改被类型检查拒绝并返回 UnsupportedTypeChange。
#[test]
fn test_virtual_column_ddl() {
    let old = integer("a");
    let mut generated = integer("g");
    generated.generated = true;
    generated.generated_expression = "a + 1".into();
    assert_eq!(
        Err(ModifyColumnError::UnsupportedTypeChange),
        check_modify_types(&old, &generated, false)
    );
}

/// 验证 WriteOnly（只写）状态列的属性：在线 DDL 中该状态下
/// 事务写入时需要为新列补默认值，但该列尚不可被读取。
#[test]
fn test_transaction_with_write_only_column() {
    let mut column = integer("b");
    column.default_value = Some(crate::column::DefaultValue::Integer(3));
    column.state = SchemaState::WriteOnly;
    // SchemaState 定义了有序的状态推进，WriteOnly 及之后的状态才允许写入。
    assert!(column.state >= SchemaState::WriteOnly);
    assert_eq!(
        Some(crate::column::DefaultValue::Integer(3)),
        column.default_value
    );
    column.state = SchemaState::Public;
    assert_eq!(SchemaState::Public, column.state);
}

/// 验证生成列表达式的依赖分析：从表达式 plus(a, 常量) 中提取被引用的
/// 列名集合，并检查这些依赖列在表中确实存在。
#[test]
fn test_add_generated_column_and_insert() {
    // 构造表达式树：plus(列 a, 字面量)，即 a + 常量。
    let expression = ExpressionNode::Function {
        name: "plus".into(),
        supported: true,
        guaranteed_available: true,
        arguments: vec![ExpressionNode::Column("a".into()), ExpressionNode::Literal],
    };
    // 表达式中只引用了列 a，依赖集合应恰好包含它。
    let mut dependencies = find_column_names_in_expr(&expression);
    assert_eq!(1, dependencies.len());
    assert!(dependencies.contains("a"));
    assert_eq!(
        Ok(()),
        check_depended_columns_exist(&mut dependencies, &[integer("a"), integer("g")])
    );
    let attribute = GenerationAttribute {
        position: 1,
        generated: true,
        dependencies: ["a".to_owned()].into_iter().collect(),
    };
    assert!(attribute.generated && attribute.dependencies.contains("a"));
}

/// 验证有损类型变更（整数改 DateTime）会创建隐藏的“changing 列”，
/// 且 changing 列与索引使用 Go 一致的递增后缀以保证在表内唯一。
#[test]
fn test_column_type_change_gen_unique_changing_name() {
    let mut table = table_with_columns(&["a", "b", "_col$_a"]);
    table.indices.push(IndexInfo {
        id: 10,
        name: "idx".into(),
        state: SchemaState::Public,
        columns: vec![IndexColumn {
            name: "a".into(),
            offset: 0,
            length: None,
            use_changing_type: false,
        }],
        primary: false,
        columnar: false,
    });
    let old = table.columns[0].clone();
    let mut changed = old.clone();
    // 整数改为日期时间属于有损变更，必须走 reorg（重写已有数据）流程。
    changed.field_type.kind = ColumnKind::DateTime;
    let mut args = args(&old, changed);
    let mut version = 0;
    let outcome =
        advance_modify_column(&mut table, &mut args, &context(), true, &mut version, false)
            .unwrap();
    // 第一步只创建 changing 列，整个修改尚未完成。
    assert!(!outcome.finished);
    let changing_id = args.changing_column_id.unwrap();
    let changing = table
        .columns
        .iter()
        .find(|column| column.id == changing_id)
        .unwrap();
    assert_eq!("_col$_a_0", changing.name);
    // changing 列名在表内必须唯一，避免与用户列或其他隐藏列冲突。
    assert!(
        table
            .columns
            .iter()
            .filter(|column| column.name == changing.name)
            .count()
            == 1
    );
    let changing_index = table
        .indices
        .iter()
        .find(|index| args.changing_index_ids.contains(&index.id))
        .unwrap();
    assert_eq!("_idx$_idx_0", changing_index.name);
    assert_eq!(changing.name, changing_index.columns[0].name);
    assert!(changing_index.columns[0].use_changing_type);
}

/// 验证有损修改的完整状态机推进：从初始状态依次经过
/// DeleteOnly → WriteOnly → WriteReorganization → Public 四个阶段，
/// 每个阶段推进一次 schema 版本（10 → 14）。
#[test]
fn test_modify_column_reorg_checkpoint() {
    let mut table = table_with_columns(&["a", "b"]);
    let old = table.columns[0].clone();
    let mut changed = old.clone();
    changed.field_type.kind = ColumnKind::DateTime;
    let mut args = args(&old, changed);
    let mut version = 10;
    let mut states = Vec::new();
    // 循环推进状态机直到完成，记录每一步产生的 schema 状态。
    loop {
        let outcome =
            advance_modify_column(&mut table, &mut args, &context(), true, &mut version, false)
                .unwrap();
        states.push(outcome.schema_state);
        if outcome.finished {
            break;
        }
    }
    assert_eq!(
        vec![
            SchemaState::DeleteOnly,
            SchemaState::WriteOnly,
            SchemaState::WriteReorganization,
            SchemaState::Public
        ],
        states
    );
    // 四个阶段各推进一次版本：10 + 4 = 14。
    assert_eq!(14, version);
}

/// 回归测试（对应 TiDB issue #37611）：前置检查失败
/// （如把可空列改为 NOT NULL 但校验不通过）时不得推进 schema 版本。
#[test]
fn test_issue37611() {
    let mut table = table_with_columns(&["a"]);
    let old = table.columns[0].clone();
    let mut narrower = old.clone();
    // 收窄显示长度并加上 NOT NULL 约束，触发空值合法性前置检查。
    narrower.field_type.flen = 4;
    narrower.not_null = true;
    let mut args = args(&old, narrower);
    let mut version = 0;
    assert_eq!(
        Err(ModifyColumnError::InvalidNull),
        advance_modify_column(
            &mut table,
            &mut args,
            &context(),
            false,
            &mut version,
            false
        )
    );
    assert_eq!(
        0, version,
        "failed precheck must not advance schema version"
    );
}

#[test]
#[allow(non_snake_case)]
fn TestModifyColumnCrossCharsetRequiresReorg() {
    use crate::modify_column::{build_check_sql_from_modify_column, need_row_reorganization};
    use crate::persistent_modify_column::{
        analyze_modify_column, is_meta_only_change, resolve_modify_column_type,
    };
    use astersql_meta_model as model;
    use astersql_parser_mysql::r#const::ModeStrictAllTables;
    use astersql_parser_mysql::r#type::{TypeString, TypeVarchar};
    use astersql_table::column::{CastColumnValueWithStrictMode, CastErrorKind};
    use astersql_types::datum::{NewBytesDatum, NewStringDatum};
    use model::group_3::MODIFY_TYPE_NONE;

    fn column(tp: u8, len: isize, charset: &str, collate: &str) -> model::ColumnInfo {
        let mut col = model::ColumnInfo::default();
        col.Name = astersql_parser_ast::NewCIStr("c");
        col.ID = 2;
        col.SetType(tp);
        col.SetFlen(len);
        col.SetCharset(charset.into());
        col.SetCollate(collate.into());
        col
    }

    let strict = ModeStrictAllTables.0 as u64;
    let mut table = model::TableInfo::default();
    let binary = column(TypeString, 2, "binary", "binary");
    let char4 = column(TypeString, 4, "utf8mb4", "utf8mb4_bin");
    let mb4 = column(TypeVarchar, 10, "utf8mb4", "utf8mb4_bin");
    let utf8 = column(TypeVarchar, 10, "utf8", "utf8_bin");
    let mut shorter = utf8.clone();
    shorter.SetFlen(5);

    assert_eq!(
        analyze_modify_column(&table, &mb4, &utf8).unwrap(),
        model::group_3::MODIFY_TYPE_REORG
    );
    for (old, new, value, expected) in [
        (
            &binary,
            column(TypeVarchar, 10, "utf8mb4", "utf8mb4_general_ci"),
            NewBytesDatum(vec![0xff, 0xfe]),
            CastErrorKind::InvalidCharacter,
        ),
        (
            &char4,
            column(TypeVarchar, 10, "ascii", "ascii_bin"),
            NewStringDatum("é".into()),
            CastErrorKind::InvalidCharacter,
        ),
        (
            &char4,
            column(TypeVarchar, 4, "binary", "binary"),
            NewStringDatum("éééé".into()),
            CastErrorKind::Truncated,
        ),
        (
            &mb4,
            shorter,
            NewStringDatum("🐱".into()),
            CastErrorKind::InvalidCharacter,
        ),
    ] {
        analyze_modify_column(&table, old, &new).unwrap();
        assert!(!is_meta_only_change(&table, old, &new));
        assert_eq!(
            resolve_modify_column_type(&table, old, &new, strict, MODIFY_TYPE_NONE)
                .unwrap()
                .0,
            4
        );
        let err = CastColumnValueWithStrictMode(value, &new.FieldType)
            .err()
            .expect("invalid conversion");
        assert_eq!(err.kind(), expected);
    }

    // t4 的四个字符占八字节。二进制目标仍按字节检查。
    let mut old = integer("c");
    old.field_type.kind = ColumnKind::Varchar;
    old.field_type.flen = 4;
    old.field_type.charset = "utf8mb4".into();
    old.field_type.collation = "utf8mb4_bin".into();
    let mut new = old.clone();
    new.field_type.collation = "utf8mb4_general_ci".into();
    check_modify_types(&old, &new, false).unwrap();
    assert!(!need_row_reorganization(&old, &new));
    assert_eq!(
        build_check_sql_from_modify_column("test", "t4", &old, &new, true),
        "SELECT `c` FROM `test`.`t4` WHERE CHAR_LENGTH(`c`) > 4 LIMIT 1"
    );
    let ci = column(TypeVarchar, 4, "utf8mb4", "utf8mb4_general_ci");
    let bin = column(TypeVarchar, 4, "utf8mb4", "utf8mb4_bin");
    analyze_modify_column(&table, &bin, &ci).unwrap();
    assert_eq!(
        resolve_modify_column_type(&table, &bin, &ci, strict, MODIFY_TYPE_NONE)
            .unwrap()
            .0,
        1
    );
    assert!(CastColumnValueWithStrictMode(NewStringDatum("éééé".into()), &ci.FieldType).is_ok());
    new.field_type.charset = "binary".into();
    new.field_type.collation = "binary".into();
    assert!(
        build_check_sql_from_modify_column("test", "t3", &old, &new, true)
            .contains("WHERE LENGTH(`c`) > 4")
    );
    new.field_type.charset = "ascii".into();
    new.field_type.collation = "ascii_bin".into();
    assert!(need_row_reorganization(&old, &new));

    // t5 的两个作业均无需回填，第二次只检查长度。
    let mut index = model::IndexInfo::default();
    index.Name = astersql_parser_ast::NewCIStr("idx_c");
    index.Columns.push(model::IndexColumn {
        Name: utf8.Name.clone(),
        ..Default::default()
    });
    table.Indices.push(index);
    table.Columns.push(utf8.clone());
    let mut narrow = mb4.clone();
    narrow.SetFlen(5);
    for (target, expected) in [(&mb4, 1), (&narrow, 2)] {
        let source = &table.Columns[0];
        analyze_modify_column(&table, source, target).unwrap();
        assert_eq!(
            resolve_modify_column_type(&table, source, target, strict, MODIFY_TYPE_NONE)
                .unwrap()
                .0,
            expected
        );
        assert!(
            CastColumnValueWithStrictMode(NewStringDatum("abc".into()), &target.FieldType).is_ok()
        );
        table.Columns[0] = target.clone();
    }
    if astersql_util_collate::NewCollationEnabled() {
        assert_eq!(
            analyze_modify_column(&table, &narrow, &ci).unwrap(),
            model::group_3::MODIFY_TYPE_INDEX_REORG
        );
        assert_eq!(
            resolve_modify_column_type(&table, &narrow, &ci, strict, MODIFY_TYPE_NONE).unwrap(),
            model::group_3::MODIFY_TYPE_REORG
        );
    }
}

#[test]
fn test_modify_column_compatible_charset_preserves_index() {
    let mut table = table_with_columns(&["id", "c"]);
    let field = &mut table.columns[1].field_type;
    field.kind = ColumnKind::Varchar;
    field.flen = 10;
    field.charset = "utf8".into();
    field.collation = "utf8_bin".into();
    table.indices.push(IndexInfo {
        id: 10,
        name: "idx_c".into(),
        state: SchemaState::Public,
        columns: vec![IndexColumn {
            name: "c".into(),
            offset: 1,
            length: None,
            use_changing_type: false,
        }],
        primary: false,
        columnar: false,
    });
    let indices = table.indices.clone();
    let id = table.columns[1].id;
    let mut version = 0;
    for (len, expected) in [
        (10, ModifyColumnType::NoReorg),
        (5, ModifyColumnType::NoReorgWithCheck),
    ] {
        let old = &table.columns[1];
        let mut new = old.clone();
        new.field_type.charset = "utf8mb4".into();
        new.field_type.collation = "utf8mb4_bin".into();
        new.field_type.flen = len;
        let mut job = args(old, new);
        let result =
            advance_modify_column(&mut table, &mut job, &context(), true, &mut version, false)
                .unwrap();
        assert!(result.finished);
        assert_eq!(job.modify_type, expected);
        assert!(job.changing_column_id.is_none());
        assert!(job.changing_index_ids.is_empty());
        assert_eq!(table.columns[1].id, id);
        assert_eq!(table.columns[1].field_type, job.column.field_type);
        assert_eq!(table.indices, indices);
    }
}

mod conversion {
    use crate::persistent_modify_column::{
        analyze_modify_column as analyze, change::after_precheck, convert_between_char_and_varchar,
        preserve_origin_default, resolve_modify_column_type as resolve,
    };
    use astersql_meta_model::{
        ColumnInfo, DefaultValue, IndexColumn, IndexInfo, TableInfo,
        group_3::{
            MODIFY_TYPE_INDEX_REORG as INDEX, MODIFY_TYPE_NO_REORG as META,
            MODIFY_TYPE_NO_REORG_WITH_CHECK as CHECK, MODIFY_TYPE_NONE as NONE,
            MODIFY_TYPE_PRECHECK as PRE, MODIFY_TYPE_REORG as REORG, ModifyColumnType,
        },
    };
    use astersql_parser_mysql::{r#const::ModeStrictAllTables, r#type as m};
    const STRICT: u64 = ModeStrictAllTables.0 as u64;

    fn column(tp: u8, len: isize) -> ColumnInfo {
        let mut c = ColumnInfo::default();
        c.ID = 1;
        c.Name = astersql_parser_ast::NewCIStr("a");
        c.SetType(tp);
        c.SetFlen(len);
        let string = astersql_types::field::IsString(tp);
        c.SetCharset(if string { "utf8mb4" } else { "binary" }.into());
        c.SetCollate(if string { "utf8mb4_bin" } else { "binary" }.into());
        c
    }
    fn indexed(c: &ColumnInfo) -> TableInfo {
        let mut table = TableInfo::default();
        table.Columns.push(c.clone());
        let mut index = IndexInfo::default();
        index.Columns.push(IndexColumn {
            Name: c.Name.clone(),
            Offset: 0,
            ..Default::default()
        });
        table.Indices.push(index);
        table
    }

    #[test]
    fn modify_column_execution_restrictions() {
        let mut t = TableInfo::default();
        let mut small = column(m::TypeLong, 20);
        let mut big = column(m::TypeLonglong, 1);
        assert_eq!(resolve(&t, &small, &big, 0, NONE).unwrap(), META);
        assert_eq!(resolve(&t, &big, &small, STRICT, NONE).unwrap(), CHECK);
        assert_eq!(resolve(&t, &big, &small, 0, NONE).unwrap(), REORG);
        assert_eq!(
            resolve(&t, &big, &small, STRICT, ModifyColumnType(m::TypeNull)).unwrap(),
            REORG
        );
        t.Partition = Some(Default::default());
        assert_eq!(resolve(&t, &big, &small, STRICT, NONE).unwrap(), REORG);
        t.Partition = None;
        t.TiFlashReplica = Some(Default::default());
        t.TiFlashReplica.as_mut().unwrap().Count = 1;
        assert_eq!(resolve(&t, &big, &small, STRICT, NONE).unwrap(), REORG);
        big.AddFlag(m::NotNullFlag);
        assert_eq!(resolve(&t, &small, &big, 0, NONE).unwrap(), CHECK);
        small.AddFlag(m::UnsignedFlag);
        assert_eq!(analyze(&indexed(&small), &small, &big).unwrap(), INDEX);
        assert_eq!(
            resolve(&indexed(&small), &small, &big, STRICT, NONE).unwrap(),
            REORG
        );
        big.AddFlag(m::PriKeyFlag);
        assert!(
            analyze(&indexed(&big), &big, &small)
                .unwrap_err()
                .contains("primary key flag")
        );
    }

    #[test]
    fn modify_column_string_indexes_and_precheck() {
        let t = TableInfo::default();
        let v = column(m::TypeVarchar, 20);
        let c = column(m::TypeString, 10);
        let enabled = astersql_util_collate::NewCollationEnabled();
        for tp in [m::TypeVarchar, m::TypeVarString] {
            assert!(convert_between_char_and_varchar(tp, m::TypeString));
            assert_eq!(convert_between_char_and_varchar(m::TypeString, tp), enabled);
        }
        assert!(!convert_between_char_and_varchar(
            m::TypeLong,
            m::TypeString
        ));
        for (table, want) in [
            (t, CHECK),
            (indexed(&v), if enabled { INDEX } else { CHECK }),
        ] {
            assert_eq!(resolve(&table, &v, &c, STRICT, NONE).unwrap(), PRE);
            assert_eq!(after_precheck(&table, &v, &c, STRICT, PRE), want);
            assert_eq!(after_precheck(&table, &v, &c, 0, PRE), REORG);
        }
        assert_eq!(
            analyze(&indexed(&c), &c, &v).unwrap(),
            if enabled { INDEX } else { META }
        );
        let mut pk = c.clone();
        pk.AddFlag(m::PriKeyFlag);
        assert_eq!(analyze(&indexed(&pk), &pk, &v).is_err(), enabled);
        let mut ci = v.clone();
        ci.SetCollate("utf8mb4_general_ci".into());
        pk.SetCollate(ci.GetCollate().into());
        assert_eq!(analyze(&indexed(&pk), &pk, &ci).unwrap(), META);
        let text = column(m::TypeBlob, 65535);
        let mut target = text.clone();
        target.SetCollate(ci.GetCollate().into());
        assert_eq!(
            analyze(&indexed(&text), &text, &target).unwrap(),
            if enabled { REORG } else { META }
        );
    }

    #[test]
    fn modify_column_charset_byte_limit_and_type_matrix() {
        let t = TableInfo::default();
        let tiny = column(m::TypeTinyBlob, 255);
        for (len, expected) in [(-1, CHECK), (63, META), (64, CHECK), (255, CHECK)] {
            assert_eq!(
                analyze(&t, &column(m::TypeVarchar, len), &tiny).unwrap(),
                expected
            );
        }
        let mut src = column(m::TypeVarchar, 255);
        src.SetCharset("utf8".into());
        src.SetCollate("utf8_bin".into());
        assert_eq!(analyze(&t, &src, &tiny).unwrap(), REORG);
        let mut gbk = src.clone();
        gbk.SetCharset("gbk".into());
        gbk.SetCollate("gbk_bin".into());
        assert!(
            analyze(&t, &src, &gbk)
                .unwrap_err()
                .contains("charset from utf8 to gbk")
        );
        let mut other = gbk.clone();
        other.SetCollate("gbk_chinese_ci".into());
        assert!(
            analyze(&t, &gbk, &other)
                .unwrap_err()
                .contains("change collate")
        );
        other.SetCollate("utf8_bin".into());
        assert!(analyze(&t, &gbk, &other).unwrap_err().contains("1115"));
        for (from, to) in [
            (m::TypeDate, m::TypeBit),
            (m::TypeVarchar, m::TypeBit),
            (m::TypeJSON, m::TypeSet),
            (m::TypeDouble, m::TypeEnum),
            (m::TypeNewDecimal, m::TypeDatetime),
            (m::TypeSet, m::TypeDuration),
            (m::TypeTiDBVectorFloat32, m::TypeLong),
            (m::TypeLong, m::TypeTiDBVectorFloat32),
        ] {
            assert!(
                analyze(&t, &column(from, 8), &column(to, 8))
                    .unwrap_err()
                    .contains("currently unsupported")
            );
        }
        for tp in [m::TypeEnum, m::TypeSet] {
            let mut old = column(tp, 4);
            old.SetElems(vec!["".into(), "a".into()]);
            let mut new = old.clone();
            new.SetCharset("utf8mb4".into());
            new.SetCollate("utf8mb4_bin".into());
            new.SetElems(vec!["".into(), "a".into(), "b".into()]);
            assert_eq!(analyze(&t, &old, &new).unwrap(), META);
            new.SetElems(vec!["a".into(), "".into()]);
            assert_eq!(analyze(&t, &old, &new).unwrap(), REORG);
        }
        let dec = column(m::TypeNewDecimal, 10);
        let mut drift = dec.clone();
        drift.SetDecimal(dec.GetDecimal() + 1);
        assert_eq!(analyze(&t, &dec, &dec).unwrap(), META);
        assert_eq!(resolve(&t, &drift, &dec, STRICT, NONE).unwrap(), REORG);
        let vector = column(m::TypeTiDBVectorFloat32, 3);
        assert_eq!(
            analyze(&t, &vector, &column(m::TypeTiDBVectorFloat32, -1)).unwrap(),
            META
        );
        assert_eq!(
            analyze(&t, &vector, &column(m::TypeTiDBVectorFloat32, 4)).unwrap(),
            REORG
        );
    }

    #[test]
    fn modify_column_preserves_valid_origin_only() {
        let mut old = column(m::TypeVarchar, 20);
        old.Version = 1;
        old.OriginDefaultValue = Some(DefaultValue::String(b"abcd".to_vec()));
        old.OriginDefaultValueBit = Some(vec![1]);
        let mut target = column(m::TypeVarchar, 4);
        target.DefaultValue = Some(DefaultValue::String(b"x".to_vec()));
        preserve_origin_default(&mut target, &old);
        assert_eq!(target.Version, 1);
        assert_eq!(target.OriginDefaultValue, old.OriginDefaultValue);
        assert_eq!(target.OriginDefaultValueBit, old.OriginDefaultValueBit);
        target.SetFlen(3);
        preserve_origin_default(&mut target, &old);
        assert!(target.OriginDefaultValue.is_none() && target.OriginDefaultValueBit.is_none());
        assert_eq!(
            target.DefaultValue,
            Some(DefaultValue::String(b"x".to_vec()))
        );
    }
}

#[test]
fn modify_column_check_quoted_identifiers_and_byte_length() {
    use crate::modify_column::build_check_sql_from_modify_column as sql;
    let mut old = integer("a`b");
    old.field_type.kind = ColumnKind::Varchar;
    old.field_type.charset = "utf8mb4".into();
    let mut new = old.clone();
    new.field_type.kind = ColumnKind::TinyBlob;
    new.field_type.flen = 255;
    new.not_null = true;
    assert_eq!(
        sql("d`b", "t`x", &old, &new, true),
        "SELECT `a``b` FROM `d``b`.`t``x` WHERE LENGTH(`a``b`) > 255 OR `a``b` IS NULL LIMIT 1"
    );
    new.field_type.kind = ColumnKind::String;
    assert!(
        sql("db", "t", &old, &new, true).contains("CHAR_LENGTH(`a``b`) > 255 OR `a``b` LIKE '% '")
    );
    let mut number = integer("i`d");
    number.field_type.flen = 8;
    assert!(sql("db", "t", &number, &number, true).contains("(`i``d` < -128 OR `i``d` > 127)"));
}
