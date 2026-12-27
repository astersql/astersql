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

// DDL 模块单元测试。
//
// DDL（Data Definition Language，数据定义语言）指 CREATE/ALTER/DROP 等
// 修改数据库对象元信息（schema）的语句。本文件测试 DDL 执行器中的
// 若干纯函数逻辑：
// - 重试间隔策略 `get_interval_from_policy`：DDL job（DDL 任务）轮询
//   等待时按策略取递增间隔，超出策略表长度后沿用最后一个间隔；
// - 建库/建表时的字符集与排序规则（charset/collation）解析，
//   重复且互相冲突的字符集选项需要报错；
// - 标识符长度校验 `check_identifier`：与 Go/TiDB 一致，
//   标识符（表名、列名等）最长 64 个字符。
//

use std::sync::atomic::Ordering;
use std::time::Duration;

// 被测函数均来自 DDL 执行器模块：
// - check_identifier: 校验标识符（表名/列名等）长度合法性；
// - get_interval_from_policy: 按重试策略表返回轮询间隔；
// - resolve_charset_collation: 解析字符集与排序规则选项。
use crate::ddl::{
    ActionType, Ddl, Job, drop_or_truncate_table_info_from_jobs, recover_snapshot_ts,
};
use crate::executor::{check_identifier, get_interval_from_policy, resolve_charset_collation};

#[test]
fn diagnostic_mode_disallows_switch_mdl() {
    let previous_in_test = astersql_util_intest::InTest.swap(true, Ordering::SeqCst);
    struct RestoreInTest(bool);
    impl Drop for RestoreInTest {
        fn drop(&mut self) {
            astersql_util_intest::InTest.store(self.0, Ordering::SeqCst);
        }
    }
    let _restore_in_test = RestoreInTest(previous_in_test);
    let restore = astersql_config::diagnosticmode::SetForTest(true);

    let mut ddl = Ddl::new("diagnostic", []);
    let result = ddl.switch_metadata_lock(true);

    restore();
    assert_eq!(
        result,
        Err(astersql_config::diagnosticmode::ErrDDLNotAllowed.clone())
    );
    assert!(ddl.metadata_lock_enabled);
}

#[test]
fn recover_snapshot_prefers_real_start_ts_like_go() {
    let mut job = Job::new(1, 2, 3, "drop table t");
    job.start_ts = 10;
    job.real_start_ts = 20;

    assert_eq!(recover_snapshot_ts(&job), 20);
    job.real_start_ts = 0;
    assert_eq!(recover_snapshot_ts(&job), 10);
}

#[test]
fn recover_candidates_filter_actions_validate_gc_and_short_circuit_like_go() {
    let mut create = Job::new(1, 1, 1, "create table t(a int)");
    create.action_type = ActionType::Other;
    create.real_start_ts = 1;
    let mut drop = Job::new(2, 1, 2, "drop table t");
    drop.action_type = ActionType::DropTable;
    drop.start_ts = 20;
    let mut truncate = Job::new(3, 1, 3, "truncate table t");
    truncate.action_type = ActionType::TruncateTable;
    truncate.real_start_ts = 30;

    let mut visited = Vec::new();
    assert!(
        drop_or_truncate_table_info_from_jobs(&[create.clone(), drop, truncate], 10, |job| {
            visited.push(job.id);
            job.id == 3
        })
        .unwrap()
    );
    assert_eq!(visited, vec![2, 3]);

    create.action_type = ActionType::DropTable;
    assert!(drop_or_truncate_table_info_from_jobs(&[create], 10, |_| false).is_err());
}

/// 验证重试间隔策略：索引在策略表范围内时返回对应间隔且标记 `changed=true`；
/// 索引超出策略表后固定返回最后一个间隔并标记 `changed=false`。
/// 该机制用于 DDL job 等待时的退避（backoff）轮询。
#[test]
fn interval_policy_uses_last_value_after_exhaustion() {
    let policy = [Duration::from_secs(1), Duration::from_secs(2)];
    assert_eq!(
        (Duration::from_secs(1), true),
        get_interval_from_policy(&policy, 0)
    );
    assert_eq!(
        (Duration::from_secs(2), true),
        get_interval_from_policy(&policy, 1)
    );
    assert_eq!(
        (Duration::from_secs(2), false),
        get_interval_from_policy(&policy, 2)
    );
    assert_eq!(
        (Duration::from_secs(2), false),
        get_interval_from_policy(&policy, 3)
    );
}

/// 验证字符集/排序规则解析：
/// - 未指定选项时回落到默认排序规则推导出的字符集（utf8mb4/utf8mb4_bin）；
/// - 显式指定字符集时采用该字符集及其默认排序规则；
/// - 同时指定多个互相冲突的字符集（utf8 与 utf8mb4）时必须返回错误，
///   对应 MySQL 中 CREATE DATABASE ... CHARACTER SET 选项冲突的语义。
#[test]
fn schema_charset_options_reject_conflicting_duplicates() {
    assert_eq!(
        ("utf8mb4".into(), "utf8mb4_bin".into()),
        resolve_charset_collation(&[], "utf8mb4_bin").unwrap()
    );
    assert_eq!(
        ("utf8".into(), "utf8_bin".into()),
        resolve_charset_collation(&[(Some("utf8".into()), None)], "utf8mb4_bin").unwrap()
    );
    assert!(
        resolve_charset_collation(
            &[(Some("utf8".into()), None), (Some("utf8mb4".into()), None),],
            "utf8mb4_bin",
        )
        .is_err()
    );
}

/// 验证标识符长度边界与 Go/TiDB 保持一致：
/// 空标识符非法，长度恰为 64 个字符合法，65 个字符则超限报错
/// （对应 MySQL 的最大标识符长度限制）。
#[test]
fn ddl_identifiers_enforce_the_go_length_boundary() {
    assert!(check_identifier("table_name", "table").is_ok());
    assert!(check_identifier("", "table").is_err());
    assert!(check_identifier(&"x".repeat(64), "table").is_ok());
    assert!(check_identifier(&"x".repeat(65), "table").is_err());
}

#[test]
fn modify_generated_column_metadata_strips_qualifiers() {
    let cases = [
        (
            "ALTER TABLE t MODIFY COLUMN b INT GENERATED ALWAYS AS (t.a + 1) STORED",
            "`a` + 1",
            true,
            vec!["a"],
        ),
        (
            "ALTER TABLE t MODIFY COLUMN c VARCHAR(100) GENERATED ALWAYS AS (LOWER(t.a)) STORED",
            "lower(`a`)",
            true,
            vec!["a"],
        ),
        (
            "ALTER TABLE t MODIFY COLUMN d INT GENERATED ALWAYS AS (t.a * t.b) VIRTUAL",
            "`a` * `b`",
            false,
            vec!["a", "b"],
        ),
        (
            "ALTER TABLE t MODIFY COLUMN d INT GENERATED ALWAYS AS (db.t.a * db.t.b) VIRTUAL",
            "`a` * `b`",
            false,
            vec!["a", "b"],
        ),
    ];
    let mut parser = astersql_parser::New();
    for (sql, expected, stored, dependencies) in cases {
        let statement = parser.ParseOneStmt(sql, "", "").expect("parse ALTER TABLE");
        let alter = statement
            .as_any()
            .downcast_ref::<astersql_parser_ast::AlterTableStmt>()
            .expect("ALTER TABLE AST");
        let definition = &alter.Specs[0].NewColumns[0];
        let column =
            crate::create_table::BuildColumnInfoFromAST(definition, 0, "utf8mb4", "utf8mb4_bin")
                .expect("MODIFY COLUMN metadata");
        assert_eq!(column.GeneratedExprString, expected, "{sql}");
        assert_eq!(column.GeneratedStored, stored, "{sql}");
        // Rust retains the parsed expression in the column definition, while
        // durable ColumnInfo carries its restored text and dependency names.
        assert!(definition.Options.iter().any(|option| option.Tp
            == astersql_parser_ast::ColumnOptionType::Generated
            && option.Expr.is_some()));
        let mut actual = column
            .Dependences
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        actual.sort_unstable();
        assert_eq!(actual, dependencies, "{sql}");
    }
}

#[test]
fn next_non_touched_partition_skips_each_dropped_definition() {
    use crate::index::{PartitionDefinition, find_next_non_touched_partition_id};
    let defs = (1..=5)
        .map(|id| PartitionDefinition {
            id,
            dropping: id == 2 || id == 3,
            adding: false,
        })
        .collect::<Vec<_>>();
    for (current, next) in [
        (1, Some(4)),
        (2, Some(4)),
        (3, Some(4)),
        (4, Some(5)),
        (5, None),
        (6, None),
    ] {
        assert_eq!(find_next_non_touched_partition_id(current, &defs), next);
    }
    assert_eq!(find_next_non_touched_partition_id(1, &defs[..3]), None);
    // Go excludes DroppingDefinitions only: membership in AddingDefinitions
    // does not change this helper's Definitions-minus-Dropping contract.
    let mut defs = defs;
    defs[3].adding = true;
    assert_eq!(find_next_non_touched_partition_id(1, &defs), Some(4));
}

#[test]
fn canonical_non_touched_cursor_matches_go_partition_definitions() {
    use astersql_meta_model::{PartitionDefinition, PartitionInfo};
    let defs = |ids: &[i64]| {
        ids.iter()
            .map(|id| PartitionDefinition {
                ID: *id,
                ..Default::default()
            })
            .collect::<Vec<_>>()
    };
    let mut pi = PartitionInfo {
        Definitions: defs(&[1, 2, 3, 4, 5]),
        DroppingDefinitions: defs(&[2, 3]),
        ..Default::default()
    };
    for (current, next) in [(1, 4), (2, 4), (3, 4), (4, 5), (5, 0), (6, 0)] {
        assert_eq!(
            crate::index::next_non_touched_partition_id(current, &pi),
            next
        );
    }
    pi.Definitions.truncate(3);
    assert_eq!(crate::index::next_non_touched_partition_id(1, &pi), 0);
}

#[test]
fn recreated_index_cursor_keeps_adding_miss_local_to_lookup() {
    use astersql_meta_model::{PartitionDefinition, PartitionInfo};
    let definition = |id| PartitionDefinition {
        ID: id,
        ..Default::default()
    };
    let partition = PartitionInfo {
        Definitions: (1..=5).map(definition).collect(),
        DroppingDefinitions: vec![definition(2), definition(3)],
        AddingDefinitions: vec![definition(6), definition(7)],
        ..Default::default()
    };
    // A missing AddingDefinitions entry is the normal untouched-partition path.
    assert_eq!(
        crate::index::next_recreated_index_partition_id(1, &partition),
        4
    );
    assert_eq!(
        crate::index::next_recreated_index_partition_id(4, &partition),
        5
    );
    assert_eq!(
        crate::index::next_recreated_index_partition_id(5, &partition),
        0
    );
    assert_eq!(
        crate::index::next_recreated_index_partition_id(6, &partition),
        7
    );
    assert_eq!(
        crate::index::next_recreated_index_partition_id(7, &partition),
        0
    );
    assert_eq!(
        crate::index::next_recreated_index_partition_id(8, &partition),
        0
    );
}

#[test]
fn non_touched_index_phase_processes_current_and_propagates_errors() {
    use crate::job_worker::JobExecutionContext;
    struct Context {
        batch_error: bool,
        checkpoint_error: bool,
        batches: usize,
        checkpoints: usize,
    }
    impl JobExecutionContext for Context {
        fn backfill_prepared_indexes(
            &mut self,
            request: crate::backfilling::IndexBackfillBatch,
        ) -> Result<crate::backfilling::BackfillTaskContext, String> {
            self.batches += 1;
            assert_eq!(request.task.physical_table_id, 5);
            assert_eq!(request.index_ids, vec![9]);
            if self.batch_error {
                return Err("index write failed".into());
            }
            Ok(crate::backfilling::BackfillTaskContext {
                done: true,
                next_key: request.task.end_key,
                ..Default::default()
            })
        }
        fn query(&mut self, sql: &str, _: &str) -> Result<Vec<Vec<String>>, String> {
            self.checkpoints += 1;
            assert!(sql.contains("physical_id=0"));
            if self.checkpoint_error {
                return Err("checkpoint write failed".into());
            }
            Ok(Vec::new())
        }
        fn with_transaction(
            &mut self,
            _: &mut dyn FnMut(&mut dyn astersql_kv::Transaction) -> Result<Vec<u8>, String>,
        ) -> Result<Vec<u8>, String> {
            unreachable!()
        }
    }
    let table = astersql_meta_model::TableInfo {
        ID: 10,
        Partition: Some(astersql_meta_model::PartitionInfo {
            Enable: true,
            Definitions: vec![astersql_meta_model::PartitionDefinition {
                ID: 5,
                ..Default::default()
            }],
            AddingDefinitions: vec![astersql_meta_model::PartitionDefinition {
                ID: 6,
                ..Default::default()
            }],
            ..Default::default()
        }),
        Indices: vec![astersql_meta_model::IndexInfo {
            ID: 9,
            Global: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let element = crate::reorg::ReorgElement {
        id: 9,
        element_type: b"_idx_".to_vec(),
    };
    let initial = crate::reorg::ReorgInfo {
        job_id: 42,
        physical_table_id: 5,
        start_key: vec![1],
        end_key: vec![2],
        element: element.clone(),
        elements: vec![element],
        ..Default::default()
    };
    let job = astersql_meta_model::group_3::Job {
        id: 42,
        ..Default::default()
    };
    for (batch_error, checkpoint_error, expected) in [
        (true, false, "index write failed"),
        (false, true, "checkpoint write failed"),
        (false, false, ""),
    ] {
        let mut context = Context {
            batch_error,
            checkpoint_error,
            batches: 0,
            checkpoints: 0,
        };
        let mut reorg = initial.clone();
        let result = crate::partition::backfill_non_touched_partition_indexes(
            &mut context,
            &job,
            &table,
            &mut reorg,
            1,
        );
        assert_eq!(
            context.batches, 1,
            "the last current partition must still be backfilled"
        );
        if expected.is_empty() {
            assert_eq!(result, Ok(true));
            assert_eq!(reorg.physical_table_id, 0);
            assert_eq!(context.checkpoints, 1);
            assert_eq!(
                crate::partition::backfill_non_touched_partition_indexes(
                    &mut context,
                    &job,
                    &table,
                    &mut reorg,
                    1
                ),
                Ok(true)
            );
            assert_eq!(context.batches, 1, "zero cursor is complete");
        } else {
            assert_eq!(result, Err(expected.into()));
            assert_eq!(reorg, initial, "failed work cannot publish the cursor");
            assert_eq!(context.checkpoints, usize::from(!batch_error));
        }
    }
}

#[test]
fn test_start_commit_3559916() {
    use crate::ddl::StartMode;
    let (tx, rx) = std::sync::mpsc::channel();
    let _probe = astersql_testkit_testfailpoint::enable_value_call(
        "github.com/pingcap/tidb/pkg/ddl/beforeDDLStart",
        move |mode| tx.send(mode.to_owned()).unwrap(),
    );
    let mut ddl = Ddl::new("startup", []);
    ddl.options.store = Some("mock".into());
    for mode in [
        StartMode::Bootstrap,
        StartMode::Upgrade,
        StartMode::Normal,
        StartMode::BR,
    ] {
        ddl.start(mode).unwrap();
        assert_eq!(rx.try_recv().unwrap(), format!("{mode:?}"));
        ddl.stop();
    }
}

#[test]
fn validate_materialized_view_source_and_log() {
    use crate::persistent_create_materialized_view::{validate_source_log, validate_source_state};
    use astersql_meta_model as m;
    let mut source = m::TableInfo {
        ID: 1,
        State: m::StatePublic,
        Name: m::ast::NewCIStr("mv_parent"),
        ..Default::default()
    };
    validate_source_state("test", &source).unwrap();
    source.View = Some(Default::default());
    assert!(
        validate_source_state("test", &source)
            .unwrap_err()
            .contains("BASE TABLE")
    );
    source.View = None;
    source.MaterializedViewBase = Some(m::MaterializedViewBaseInfo {
        MLogID: 2,
        ..Default::default()
    });
    let log = m::TableInfo {
        ID: 2,
        State: m::StatePublic,
        MaterializedViewLog: Some(m::MaterializedViewLogInfo {
            BaseTableID: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    validate_source_log("test", &source, &log).unwrap();
    for case in 0..3 {
        let mut bad = log.clone();
        match case {
            0 => bad.ID = 3,
            1 => bad.MaterializedViewLog = None,
            _ => bad.MaterializedViewLog.as_mut().unwrap().BaseTableID = 3,
        }
        assert!(
            validate_source_log("test", &source, &bad)
                .err()
                .unwrap()
                .contains("is not a materialized view log")
        );
    }
    for auxiliary in [
        log,
        m::TableInfo {
            MaterializedViewShadow: Some(Default::default()),
            ..Default::default()
        },
    ] {
        assert!(
            validate_source_state("test", &auxiliary)
                .unwrap_err()
                .contains("BASE TABLE")
        );
    }
}

#[test]
fn validate_materialized_view_nesting_depth() {
    use crate::persistent_create_materialized_view::validate_nesting_depth;
    use astersql_meta_model as m;
    let node = |id: i64| m::TableInfo {
        ID: id,
        MaterializedView: (id > 0).then(|| m::MaterializedViewInfo {
            BaseTableIDs: vec![id - 1],
            ..Default::default()
        }),
        ..Default::default()
    };
    for depth in [15, 16] {
        let mut root = node(depth);
        root.MaterializedView
            .as_mut()
            .unwrap()
            .BaseTableIDs
            .insert(0, 5);
        let mut leaf_reads = 0;
        let result = validate_nesting_depth(&root, |id| {
            if id == 0 {
                leaf_reads += 1
            }
            Ok(node(id))
        });
        assert_eq!(leaf_reads, 1);
        if depth == 15 {
            result.unwrap()
        } else {
            assert!(
                result
                    .unwrap_err()
                    .contains("nesting depth exceeds maximum of 16")
            )
        }
    }
    assert!(
        validate_nesting_depth(&node(1), |_| Ok(node(1)))
            .unwrap_err()
            .contains("maximum of 16")
    );
    assert_eq!(
        validate_nesting_depth(&node(1), |_| Err("missing source".into())).unwrap_err(),
        "missing source"
    );
}

#[test]
#[allow(non_snake_case)]
fn TestDetectAndUpdateClassicCompatibility() {
    use crate::ddl::detect_and_update_classic_compatibility_once as detect;
    use astersql_kv as kv;
    use astersql_meta_model::group_3::{JobVersion, get_job_ver_in_use, set_job_ver_in_use};
    use astersql_meta_model::{GetGlobalIndexV1Supported, SetGlobalIndexV1Supported};
    use astersql_sessionctx_vardef::{
        IsLegacyECDSASessionTokenDisabled as disabled, SetLegacyECDSASessionTokenDisabled as set,
    };
    use astersql_store_mockstore_mockstorage::{KVStore, NewMockStorage};
    if astersql_config_kerneltype::IsNextGen() {
        assert!(disabled());
        return;
    }
    struct Restore(JobVersion, bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_job_ver_in_use(self.0);
            SetGlobalIndexV1Supported(self.1);
            set(self.2);
        }
    }
    let _restore = Restore(
        get_job_ver_in_use(),
        GetGlobalIndexV1Supported(),
        disabled(),
    );
    let store = || NewMockStorage(KVStore::NewMemoryWithWallClockTSO(), None).unwrap();
    let persisted = |store: &dyn kv::Storage| {
        astersql_meta::legacy_ecdsa_session_token_disabled(
            &kv::Context::default(),
            store.GetSnapshot(kv::MaxVersion).as_ref(),
        )
        .unwrap()
    };
    let scan = |store: &dyn kv::Storage, versions: &[&str]| {
        detect(store, || {
            Ok(versions.iter().map(|v| v.to_string()).collect())
        })
    };
    let minimum = "8.0.11-TiDB-v8.5.9";
    let old = "8.0.11-TiDB-v8.5.8";
    set(false);
    crate::ddl::standalone_classic_compatibility();
    assert_eq!(get_job_ver_in_use(), JobVersion::V2);
    assert!(GetGlobalIndexV1Supported());
    assert!(!disabled());
    for (versions, job, index, done) in [
        (vec![], JobVersion::V2, true, false),
        (vec!["unknown"], JobVersion::V1, false, false),
        (vec!["8.0.11-TiDB-invalid"], JobVersion::V1, false, false),
        (vec!["8.0.11-TiDB-v8.3.9"], JobVersion::V1, false, false),
        (vec!["8.0.11-TiDB-v8.4.0"], JobVersion::V2, false, false),
        (vec!["8.0.11-TiDB-v8.5.6"], JobVersion::V2, true, false),
        (vec![old, minimum], JobVersion::V2, true, false),
        (vec!["8.0.11-TiDB-v8.5.9-alpha"], JobVersion::V2, true, true),
        (vec![minimum, minimum], JobVersion::V2, true, true),
        (
            vec![minimum, "8.0.11-TiDB-v9.0.0-alpha"],
            JobVersion::V2,
            true,
            true,
        ),
    ] {
        set(false);
        let db = store();
        assert_eq!(scan(db.as_ref(), &versions).unwrap(), done);
        assert_eq!(job, get_job_ver_in_use());
        assert_eq!(index, GetGlobalIndexV1Supported());
        assert_eq!(disabled(), done);
        assert_eq!(persisted(db.as_ref()), done);
    }
    set(false);
    let db = store();
    {
        let _scenario = fail::FailScenario::setup();
        fail::cfg("mockCommitErrorInNewTxn", "return(no_retry)").unwrap();
        assert!(
            scan(db.as_ref(), &[minimum])
                .unwrap_err()
                .contains("mock commit error")
        );
        assert!(!disabled() && !persisted(db.as_ref()));
    }
    assert!(scan(db.as_ref(), &[minimum]).unwrap());
    set(false);
    assert!(!scan(db.as_ref(), &["unknown"]).unwrap());
    assert!(disabled());
    assert!(scan(db.as_ref(), &[old]).unwrap());
    assert!(disabled());
    set(false);
    assert!(detect(db.as_ref(), || Err("registry failure".into())).is_err());
    assert!(disabled());
}
