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

// Port of `pkg/meta/meta_test.go`.
// Exercises the real Mutator / key helpers against the in-memory harness KV,
// matching Go assertions without mockstore/Unistore/session bootstrap.
//
// 使用 harness 内存 KV 验证 Mutator / 键助手 / 策略与 AutoID 等路径，
// 对齐 Go 断言且不依赖 mockstore、Unistore 或完整 session 启动。

use std::collections::HashSet;

use astersql_meta::*;

/// 构造绑定默认事务的空 Mutator，供各用例复用。
fn mutator() -> Mutator {
    new_mutator(kv::Transaction::default(), Vec::new())
}

#[test]
fn go_merge_12_starter_bootstrap_version_is_independent() {
    let mut m = mutator();
    assert_eq!(m.get_starter_bootstrap_version().unwrap(), 0);
    m.finish_bootstrap(7).unwrap();
    m.finish_starter_bootstrap(1).unwrap();
    assert_eq!(m.get_starter_bootstrap_version().unwrap(), 1);
    m.finish_starter_bootstrap(10).unwrap();
    assert_eq!(m.get_starter_bootstrap_version().unwrap(), 10);
    assert_eq!(m.get_bootstrap_version().unwrap(), 7);
}

#[test]
fn go_merge_18_reader_exposes_starter_bootstrap_version() {
    let mut m = mutator();
    m.finish_starter_bootstrap(8).unwrap();
    let reader: &dyn reader::Reader = &m;
    assert_eq!(reader.get_starter_bootstrap_version().unwrap(), 8);
}

/// Corresponds to Go `TestPlacementPolicy`.
/// Placement Policy（放置策略）的创建、更新与列表。
#[test]
fn test_placement_policy() {
    let mut m = mutator();
    let mut policy = model::PolicyInfo {
        id: 1,
        name: ast::CiString::new("aa"),
    };
    m.create_policy(&policy).unwrap();
    assert_eq!(policy.id, 1);
    assert!(m.create_policy(&policy).is_err());
    assert_eq!(m.get_policy(1).unwrap(), policy);

    policy.name = ast::CiString::new("bb");
    m.update_policy(&policy).unwrap();
    assert_eq!(m.get_policy(1).unwrap(), policy);
    assert_eq!(m.list_policies().unwrap(), vec![policy.clone()]);
}

/// Corresponds to Go `TestMaskingPolicy`.
/// Masking Policy（脱敏策略）CRUD 与列表。
#[test]
fn test_masking_policy() {
    let mut m = mutator();
    let mut policy = model::MaskingPolicyInfo {
        id: 1,
        name: ast::CiString::new("mp1"),
    };
    m.create_masking_policy(&policy).unwrap();
    assert_eq!(
        m.create_masking_policy(&policy).unwrap_err().to_string(),
        "[meta:8268]masking policy id : 1 already exists"
    );
    let missing = "[meta:8269]masking policy id : 2 doesn't exist";
    assert_eq!(m.get_masking_policy(2).unwrap_err().to_string(), missing);
    let mut absent = policy.clone();
    absent.id = 2;
    assert_eq!(
        m.update_masking_policy(&absent).unwrap_err().to_string(),
        missing
    );
    assert_eq!(m.get_masking_policy(1).unwrap(), policy);

    policy.name = ast::CiString::new("mp1-updated");
    m.update_masking_policy(&policy).unwrap();
    assert_eq!(m.get_masking_policy(1).unwrap(), policy);
    assert_eq!(m.list_masking_policies().unwrap(), vec![policy]);
}

/// Corresponds to Go `TestResourceGroup`.
/// Resource Group（资源组）默认组、增删改与列表。
#[test]
fn test_resource_group() {
    let mut m = mutator();
    let groups = m.list_resource_groups().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], default_group_meta_for_test());

    let group_id = 2;
    let mut rg = model::ResourceGroupInfo {
        id: group_id,
        name: ast::CiString::new("aa"),
        ru_per_sec: 100,
        burst_limit: 0,
        priority: ast::MEDIUM_PRIORITY_VALUE,
    };
    m.add_resource_group(&rg).unwrap();
    assert_eq!(m.get_resource_group(group_id).unwrap().ru_per_sec, 100);
    assert_eq!(m.list_resource_groups().unwrap().len(), 2);

    rg.ru_per_sec = 200;
    m.update_resource_group(&rg).unwrap();
    assert_eq!(m.get_resource_group(group_id).unwrap().ru_per_sec, 200);

    m.drop_resource_group(group_id).unwrap();
    assert!(m.get_resource_group(group_id).is_err());
}

/// Corresponds to Go `TestMeta` (core database/table/auto-id paths).
/// 核心路径：建库建表、AutoID 读写、全局 ID、SchemaDiff、DDL 历史。
#[test]
fn test_meta() {
    let txn = kv::Transaction::default();
    let mut m = new_mutator(txn.clone(), Vec::new());
    assert!(!m.get_legacy_ecdsa_session_token_disabled().unwrap());
    for _ in 0..2 {
        m.set_legacy_ecdsa_session_token_disabled().unwrap();
    }
    assert!(m.get_legacy_ecdsa_session_token_disabled().unwrap());
    let reopened = new_mutator(txn.clone(), Vec::new());
    assert!(reopened.get_legacy_ecdsa_session_token_disabled().unwrap());
    assert!(
        new_reader(txn.snapshot())
            .get_legacy_ecdsa_session_token_disabled()
            .unwrap()
    );
    let db = model::DbInfo {
        id: 1,
        name: ast::CiString::new("a"),
        charset: "utf8mb4".into(),
        collate: "utf8mb4_bin".into(),
    };
    m.create_database(&db).unwrap();
    assert!(m.create_database(&db).is_err());

    let mut table = model::TableInfo {
        id: 1,
        name: ast::CiString::new("t"),
        version: model::TABLE_INFO_VERSION_5,
        has_auto_increment_column: true,
        auto_random_bits: 5,
        ..Default::default()
    };
    m.create_table_and_set_auto_id(
        1,
        &table,
        &model::AutoIdGroup {
            row_id: 10,
            increment_id: 20,
            random_id: 30,
        },
    )
    .unwrap();
    table.name = ast::CiString::new("t2");
    m.update_table(1, &mut table).unwrap();
    assert_eq!(table.revision, 1);

    let loaded = m.get_table(1, 1).unwrap().unwrap();
    assert_eq!(loaded.name.original, "t2");
    assert_eq!(loaded.revision, 1);
    assert_eq!(
        m.list_tables(&context::Context::default(), 1)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(m.list_simple_tables(1).unwrap()[0].name.original, "t2");

    let table2 = model::TableInfo {
        id: 2,
        name: ast::CiString::new("t_batch"),
        ..Default::default()
    };
    m.create_table_or_view(1, &table2).unwrap();
    let batch = m
        .get_tables(&context::Context::default(), 1, &[2, 99, 1, 2])
        .unwrap();
    assert_eq!(batch.len(), 4);
    assert_eq!(batch[0].as_ref().unwrap().name.original, "t_batch");
    assert!(batch[1].is_none());
    assert_eq!(batch[2].as_ref().unwrap().name.original, "t2");
    assert_eq!(batch[3].as_ref().unwrap().name.original, "t_batch");
    assert!(batch.iter().flatten().all(|table| table.db_id == 1));
    assert!(
        m.get_tables(&context::Context::default(), 999, &[])
            .unwrap()
            .is_empty()
    );
    assert!(
        m.get_tables(&context::Context::default(), 999, &[1])
            .is_err()
    );
    let cancelled = context::Context::default();
    cancelled.cancel();
    assert!(m.get_tables(&cancelled, 1, &[1]).is_err());
    let reader: &dyn reader::Reader = &m;
    assert_eq!(
        reader
            .get_tables(&context::Context::default(), 1, &[1, 404])
            .unwrap()
            .len(),
        2
    );

    let mut accessors = m.get_auto_id_accessors(1, 1);
    assert_eq!(
        accessors.get().unwrap(),
        model::AutoIdGroup {
            row_id: 10,
            increment_id: 20,
            random_id: 30
        }
    );
    assert_eq!(accessors.row_id().inc(3).unwrap(), 13);
    drop(accessors);

    assert_eq!(m.gen_global_id().unwrap(), 1);
    assert_eq!(m.gen_global_ids(3).unwrap(), vec![2, 3, 4]);
    assert_eq!(m.get_global_id().unwrap(), 4);

    assert_eq!(m.gen_schema_versions(2).unwrap(), 2);
    assert_eq!(m.get_schema_version_with_non_empty_diff().unwrap(), 1);
    m.set_schema_diff(&model::SchemaDiff { version: 2 })
        .unwrap();
    assert_eq!(m.get_schema_version_with_non_empty_diff().unwrap(), 2);

    let job = model::Job {
        id: 9,
        schema_name: "a".into(),
        table_name: "t2".into(),
        raw_args: Vec::new(),
    };
    m.add_history_ddl_job_public(&job, true).unwrap();
    assert_eq!(m.get_history_ddl_count().unwrap(), 1);
    assert_eq!(m.get_history_ddl_job(9).unwrap().unwrap(), job);
}

/// Corresponds to Go `TestSnapshot` (reader sees committed mutator state).
/// 快照 Reader 应能读到同一底层 state 上 Mutator 写入的库信息。
#[test]
fn test_snapshot() {
    let txn = kv::Transaction::default();
    let snapshot = txn.snapshot();
    let mut m = new_mutator(txn, Vec::new());
    let db = model::DbInfo::public_system(7, "snap", "utf8mb4", "utf8mb4_bin");
    m.create_database(&db).unwrap();
    let reader = new_reader(snapshot);
    assert_eq!(reader.get_database(7).unwrap().unwrap().name.lower, "snap");
}

/// Corresponds to Go `TestElement`.
/// Element（列/索引元素）编解码与非法前缀错误。
#[test]
fn test_element() {
    for type_key in [COLUMN_ELEMENT_KEY.as_slice(), INDEX_ELEMENT_KEY.as_slice()] {
        let element = Element {
            id: -9,
            type_key: type_key.to_vec(),
        };
        let encoded = element.encode_element();
        assert_eq!(encoded.len(), 13);
        let decoded = decode_element(&encoded).unwrap();
        assert_eq!(decoded.id, -9);
        assert_eq!(decoded.type_key, type_key);
    }
    assert!(decode_element(b"_bad_12345678").is_err());
}

/// Corresponds to Go `BenchmarkGenGlobalIDs` / `BenchmarkGenGlobalIDOneByOne`.
/// 批量与逐个生成全局 ID 后水位一致。
#[test]
fn test_gen_global_ids_paths() {
    let mut m = mutator();
    let ids = m.gen_global_ids(32).unwrap();
    assert_eq!(ids.len(), 32);
    assert_eq!(ids[0], 1);
    assert_eq!(ids[31], 32);
    for _ in 0..8 {
        m.gen_global_id().unwrap();
    }
    assert_eq!(m.get_global_id().unwrap(), 40);
}

/// Corresponds to Go key helper tests.
/// 各类 meta 键的编码、前缀判断与解析往返。
#[test]
fn test_key_helpers() {
    let db_id = 10_i64;
    let db = db_key(db_id);
    assert!(is_db_key(&db));
    assert_eq!(parse_db_key(&db).unwrap(), db_id);

    let table = table_key(db_id);
    assert!(is_table_key(&table));
    assert_eq!(parse_table_key(&table).unwrap(), db_id);

    let auto = auto_table_id_key(db_id);
    assert!(is_auto_table_id_key(&auto));
    assert_eq!(parse_auto_table_id_key(&auto).unwrap(), db_id);

    let random = auto_random_table_id_key(db_id);
    assert!(is_auto_random_table_id_key(&random));
    assert_eq!(parse_auto_random_table_id_key(&random).unwrap(), db_id);

    let seq = sequence_key(db_id);
    assert!(is_sequence_key(&seq));
    assert_eq!(parse_sequence_key(&seq).unwrap(), db_id);
}

/// Corresponds to Go `TestIterDatabases`.
/// 遍历数据库列表，以及回调中途返回错误时停止。
#[test]
fn test_iter_databases() {
    let mut m = mutator();
    for (id, name) in [(1, "db1"), (2, "db2"), (3, "db3")] {
        m.create_database(&model::DbInfo {
            id,
            name: ast::CiString::new(name),
            charset: String::new(),
            collate: String::new(),
        })
        .unwrap();
    }
    let mut names = Vec::new();
    m.iter_databases(|info| {
        names.push(info.name.original.clone());
        Ok(())
    })
    .unwrap();
    names.sort();
    assert_eq!(names, vec!["db1", "db2", "db3"]);

    let mut count = 0;
    let err = m
        .iter_databases(|_| {
            count += 1;
            if count == 2 {
                Err(errors::new("stop"))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
    assert!(err.to_string().contains("stop"));
    assert_eq!(count, 2);
}

/// Corresponds to Go `TestCreateMySQLDatabase`.
/// 已有 mysql 沿用原 ID，空库按内核分配 ID。
#[test]
fn test_create_mysql_database() {
    let reserved = metadef::SYSTEM_DATABASE_ID;
    for id in [0, 1, 10, reserved] {
        let mut m = mutator();
        if id != 0 {
            m.create_sys_database_by_id("mysql", id).unwrap();
            m.finish_bootstrap(1).unwrap();
        }
        let want = if id != 0 {
            id
        } else if kerneltype::is_next_gen() {
            reserved
        } else {
            1
        };
        for _ in 0..2 {
            assert_eq!(m.create_mysql_database_if_not_exists().unwrap(), want);
        }
        if want != reserved {
            assert!(m.get_database(reserved).unwrap().is_none());
        }
    }
}

/// Corresponds to Go `TestIsTableInfoMustLoad`.
/// 表 JSON 含外键/分区/affinity 等特殊属性时必须加载完整 TableInfo。
#[test]
fn test_is_table_info_must_load() {
    assert!(is_table_info_must_load_public(
        br#"{"fk_info":null,"partition":{"expr":"a"},"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null}"#
    ));
    assert!(is_table_info_must_load_public(
        br#"{"fk_info":null,"partition":null,"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null,"affinity":{"level":"s"}}"#
    ));
    assert!(is_table_info_must_load_public(
        br#"{"fk_info":[{"id":1}],"partition":null,"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null}"#
    ));
    assert!(!is_table_info_must_load_public(
        br#"{"fk_info":null,"partition":null,"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null}"#
    ));
}

/// Corresponds to Go `TestIsTableInfoMustLoadSubStringsOrder`.
/// must-load 子串检查顺序与 Go 常量表一致。
#[test]
fn test_is_table_info_must_load_sub_strings_order() {
    assert_eq!(CHECK_ATTRIBUTES_IN_ORDER.len(), 7);
    assert_eq!(CHECK_ATTRIBUTES_IN_ORDER[0].attr, r#""partition":null"#);
    assert_eq!(CHECK_ATTRIBUTES_IN_ORDER[6].attr, r#""affinity":{"#);
}

/// Corresponds to Go `TestTableNameExtract`.
/// 从表 JSON 快速提取 id/name，含转义字符。
#[test]
fn test_table_name_extract() {
    assert_eq!(unescape(r#"a\"b\\c"#), "a\"b\\c");
    let encoded = br#"{"id":11,"name":{"O":"Orders\"X","L":"orders\"x"},"cols":[]}"#;
    let info = fast_unmarshal_table_name_info(encoded).unwrap();
    assert_eq!(info.id, 11);
    assert_eq!(info.name.original, "Orders\"X");
}

#[test]
fn TestIsJobMatch() {
    let mut job = astersql_meta_model::group_3::Job {
        schema_name: "db1".into(),
        table_name: "t1".into(),
        ..Default::default()
    };
    let data = job.encode(true).unwrap();
    let cases: &[(&str, &[&str], &[&str], bool)] = &[
        ("no filters", &[], &[], true),
        ("schema matches", &["db1"], &[], true),
        ("schema differs", &["db2"], &[], false),
        ("table matches", &[], &["t1"], true),
        ("table differs", &[], &["t2"], false),
        ("both match", &["db1"], &["t1"], true),
        ("same table in another schema", &["db2"], &["t1"], false),
        ("same schema with another table", &["db1"], &["t2"], false),
        ("both differ", &["db2"], &["t2"], false),
        (
            "multiple schemas and tables",
            &["db2", "db1"],
            &["t2", "t1"],
            true,
        ),
    ];
    let names = |values: &[&str]| values.iter().copied().map(String::from).collect();
    for &(name, schemas, tables, expected) in cases {
        let matched = is_job_match(&data, &names(schemas), &names(tables)).unwrap();
        assert_eq!(matched, expected, "{name}");
    }
}

/// Corresponds to Go `TestNameExtractFromJob`.
/// 从 DDL Job JSON 提取 schema/table 名并做匹配。
#[test]
fn test_name_extract_from_job() {
    let job = br#"{"schema_name":"app","table_name":"orders"}"#;
    let (schema, table) = extract_schema_and_table_name_from_job(job).unwrap();
    assert_eq!(schema, "app");
    assert_eq!(table, "orders");
    let schemas = HashSet::from(["app".to_owned()]);
    let tables = HashSet::from(["orders".to_owned()]);
    assert!(is_job_match(job, &schemas, &tables).unwrap());
    assert!(!is_job_match(job, &HashSet::from(["other".to_owned()]), &tables).unwrap());
}

/// Corresponds to Go bootstrap-related special-attribute checks that do not
/// need a full session/DDL stack: must-load markers stay true for FK/partition/
/// affinity payloads used after bootstrap.
/// Bootstrap 后常见特殊属性载荷仍应标记为 must-load。
#[test]
fn test_infoschema_special_attribute_markers() {
    for payload in [
        br#"{"fk_info":[{"id":1}],"partition":null,"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null}"#.as_slice(),
        br#"{"fk_info":null,"partition":{"expr":"a"},"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null}"#.as_slice(),
        br#"{"fk_info":null,"partition":null,"Lock":null,"tiflash_replica":null,"temp_table_type":1,"policy_ref_info":null,"ttl_info":null}"#.as_slice(),
    ] {
        assert!(is_table_info_must_load_public(payload));
    }
}

/// Corresponds to Go `TestIsDatabaseExist`.
/// 按 ID 判断库是否存在。
#[test]
fn test_is_database_exist() {
    let mut m = mutator();
    assert!(!m.is_database_exist(123).unwrap());
    m.create_sys_database_by_id("aaa", 123).unwrap();
    assert!(m.is_database_exist(123).unwrap());
}

/// Corresponds to Go `TestBootTableVersion`.
/// nextgen 启动表版本与 DDL 表版本读写。
#[test]
fn test_boot_table_version() {
    let mut m = mutator();
    assert_eq!(
        m.get_nextgen_boot_table_version().unwrap(),
        NextGenBootTableVersion::Init as i32
    );
    m.set_nextgen_boot_table_version(NextGenBootTableVersion::Base)
        .unwrap();
    assert_eq!(
        m.get_nextgen_boot_table_version().unwrap(),
        NextGenBootTableVersion::Base as i32
    );
    assert_eq!(
        m.get_ddl_table_version().unwrap(),
        DDLTableVersion::Init as i32
    );
}

/// Corresponds to Go `TestCreateSysDatabaseByIDIfNotExists`.
/// 按固定 ID 创建系统库，重复调用幂等。
#[test]
fn test_create_sys_database_by_id_if_not_exists() {
    let mut m = mutator();
    m.create_sys_database_by_id_if_not_exists("aaa", 123)
        .unwrap();
    assert!(m.is_database_exist(123).unwrap());
    m.create_sys_database_by_id_if_not_exists("aaa", 123)
        .unwrap();
}

/// Corresponds to Go `TestSetGetDXFScheduleTuneFactors` (classic skips).
/// DXF 调度调优因子（仅 nextgen）；classic 内核直接跳过。
#[test]
fn test_set_get_dxf_schedule_tune_factors() {
    if !kerneltype::is_next_gen() {
        return;
    }
    let mut m = mutator();
    assert!(m.get_dxf_schedule_tune_factors("ks").unwrap().is_none());
    let factors = schstatus::TtlTuneFactors {
        amplify_factor: 1.5,
    };
    m.set_dxf_schedule_tune_factors("ks", &factors).unwrap();
    assert_eq!(
        m.get_dxf_schedule_tune_factors("ks")
            .unwrap()
            .unwrap()
            .amplify_factor,
        1.5
    );
}

/// Corresponds to Go must-load / name-info microbenchmarks.
/// must-load 与表名快速反序列化热路径冒烟。
#[test]
fn test_must_load_and_name_info_hot_paths() {
    let payload = br#"{"fk_info":null,"partition":null,"Lock":null,"tiflash_replica":null,"temp_table_type":0,"policy_ref_info":null,"ttl_info":null}"#;
    for _ in 0..64 {
        assert!(!is_table_info_must_load_public(payload));
        let _ = fast_unmarshal_table_name_info(br#"{"id":1,"name":{"O":"t","L":"t"}}"#).unwrap();
    }
}

#[test]
fn port_da76b94491_metadata_scan_serial_callback_and_errors() {
    use std::sync::{Arc, Mutex};
    let transaction = kv::Transaction::default();
    let store = kv::Storage {
        state: transaction.state.clone(),
    };
    let mut m = new_mutator(transaction, Vec::new());
    m.create_database(&model::DbInfo {
        id: 1,
        name: ast::CiString::new("test"),
        ..Default::default()
    })
    .unwrap();
    for id in 1..=3 {
        m.create_table_or_view(
            1,
            &model::TableInfo {
                id,
                ..Default::default()
            },
        )
        .unwrap();
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_callback = seen.clone();
    futures::executor::block_on(iter_all_tables(
        context::Context::default(),
        store.clone(),
        0,
        15,
        move |table| {
            // try_lock asserts that the callback can mutate shared state serially.
            let mut seen = seen_callback
                .try_lock()
                .expect("overlapping metadata callbacks");
            assert_eq!(table.db_id, 1);
            seen.push(table.id);
            Ok(())
        },
    ))
    .unwrap();
    let mut ids = seen.lock().unwrap().clone();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2, 3]);
    let seen = Arc::new(Mutex::new(0));
    let callback_seen = seen.clone();
    let error = futures::executor::block_on(iter_all_tables(
        context::Context::default(),
        store.clone(),
        0,
        1,
        move |_| {
            *callback_seen.lock().unwrap() += 1;
            Err(errors::new("job push failed"))
        },
    ))
    .unwrap_err();
    assert_eq!(error.to_string(), "job push failed");
    assert_eq!(*seen.lock().unwrap(), 1);
    let ctx = context::Context::default();
    let callback_ctx = ctx.clone();
    let seen = Arc::new(Mutex::new(0));
    let callback_seen = seen.clone();
    let error = futures::executor::block_on(iter_all_tables(ctx, store.clone(), 0, 1, move |_| {
        *callback_seen.lock().unwrap() += 1;
        callback_ctx.cancel();
        Ok(())
    }))
    .unwrap_err();
    assert_eq!(error.to_string(), "context canceled");
    assert_eq!(
        *seen.lock().unwrap(),
        1,
        "cancellation must stop the next table"
    );
    let ctx = context::Context::default();
    ctx.cancel();
    let error = futures::executor::block_on(iter_all_tables(ctx, store, 0, 1, |_| {
        panic!("cancelled scan must not emit a table")
    }))
    .unwrap_err();
    assert_eq!(error.to_string(), "context canceled");
}

#[test]
fn test_get_schema_diff_committs_commit_61709c5() {
    assert_eq!(
        get_schema_diff_commit_ts(7, 101, |key, ts| {
            assert_eq!(key.0, transaction_meta_string_key(b"Diff:7").0);
            assert_eq!(ts, 101);
            Ok(Some(92))
        })
        .unwrap(),
        92
    );
    for write in [None, Some(0), Some(102)] {
        assert!(
            get_schema_diff_commit_ts(7, 101, |_, _| Ok(write))
                .unwrap_err()
                .contains("no Write MVCC")
        );
    }
    assert_eq!(
        get_schema_diff_commit_ts(7, 101, |_, _| Err("read failed".into())).unwrap_err(),
        "read failed"
    );
}

#[test]
fn test_get_system_db_id() {
    let reserved = metadef::SYSTEM_DATABASE_ID;
    for (id, mixed) in [
        (0, false),
        (reserved, false),
        (1, false),
        (10, false),
        (11, false),
        (10, true),
    ] {
        let mut m = mutator();
        m.create_sys_database_by_id("other", 2).unwrap();
        if id != 0 {
            m.create_sys_database_by_id("mysql", id).unwrap();
        }
        if mixed {
            m.create_sys_database_by_id("mysql", reserved).unwrap();
        }
        let legacy = get_legacy_system_db_id(|key| {
            m.get_database(key)
                .map(|db| db.filter(|db| db.name.lower == "mysql").map(|db| db.id))
        })
        .unwrap();
        assert_eq!(legacy, if (1..=10).contains(&id) { id } else { 0 });
        assert_eq!(
            Reader::is_legacy_next_gen(&m).unwrap(),
            kerneltype::is_next_gen() && id != reserved && !mixed
        );
        assert_eq!(
            Reader::get_system_db_id(&m).unwrap(),
            if kerneltype::is_next_gen() && mixed {
                reserved
            } else if kerneltype::is_next_gen() && id == 11 {
                0
            } else {
                id
            }
        );
    }
    let mut reads = vec![];
    let missing = nextgen_system_db_id(|id| {
        reads.push(id);
        Ok::<_, ()>(None)
    })
    .unwrap();
    assert_eq!(missing, 0);
    assert_eq!(
        reads,
        std::iter::once(reserved).chain(1..=10).collect::<Vec<_>>()
    );
    assert_eq!(
        nextgen_system_db_id(|id| if id == 1 { Err("read") } else { Ok(None) }),
        Err("read")
    );
    assert_eq!(
        nextgen_system_db_id(|id| {
            assert_eq!(id, reserved);
            Ok::<_, ()>(Some(id))
        }),
        Ok(reserved)
    );
}

#[test]
fn TestHistoryDDLJobIteratorLowerBound() {
    let mut m = mutator();
    for id in [10, 20, 30, 40] {
        let job = model::Job {
            id,
            schema_name: "db".into(),
            table_name: if id == 30 { "other" } else { "target" }.into(),
            ..Default::default()
        };
        m.add_history_ddl_job_public(&job, true).unwrap();
    }
    for (min, table, expected, scanned) in [
        (20, "target", vec![40, 20], vec![40, 30, 20]),
        (21, "target", vec![40], vec![40, 30]),
        (20, "missing", vec![], vec![40, 30, 20]),
        (41, "target", vec![], vec![]),
        (1, "target", vec![40, 20, 10], vec![40, 30, 20, 10]),
        (0, "target", vec![40, 20, 10], vec![40, 30, 20, 10]),
        (-1, "target", vec![40, 20, 10], vec![40, 30, 20, 10]),
    ] {
        let mut iter = m
            .get_last_history_ddl_jobs_iterator_with_filter(
                HashSet::from(["db".into()]),
                HashSet::from([table.into()]),
                min,
            )
            .unwrap();
        let mut jobs = Vec::new();
        while let Some(job) = iter.get_last_jobs(1).unwrap().first() {
            jobs.push(job.id);
        }
        assert_eq!(jobs, expected, "{min}");
        assert!(iter.get_last_jobs(1).unwrap().is_empty());
        assert_eq!(
            iter.iter.lower_bound,
            (min > 0).then(|| ddl_job_history_key(&m, min))
        );
        let keys: Vec<_> = scanned
            .into_iter()
            .map(|id| ddl_job_history_key(&m, id))
            .collect();
        assert_eq!(iter.iter.scanned_keys, keys, "{min}");
    }
}
