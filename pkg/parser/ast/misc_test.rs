// Copyright 2026 AsterSQL.
// Copyright 2016 PingCAP, Inc.
// Licensed under the Apache License, Version 2.0.
// Copyright 2026 AsterSQL.
// `misc` 相关访问者覆盖与语句还原的单元测试。
//
// 验证杂项/DDL/DML 节点 accept 计数、敏感语句脱敏、优化器提示还原、
// BRIE/COMPACT/PLAN REPLAYER/QUERY WATCH/TRAFFIC/SET PASSWORD 行为。

use crate::misc::*;
use crate::{
    AdminStmt, AdminStmtType, DeleteStmt, DoStmt, ExplainStmt, InsertStmt, Node, SelectStmt,
    ShowStmt, UpdateStmt, Visitor,
};

/// 测试用访问者：统计 enter/leave，并可跳过子树。
#[derive(Default)]
struct Counter {
    enter: usize,
    leave: usize,
    skip: bool,
}
impl Visitor for Counter {
    fn enter(&mut self, _: &dyn Node) -> bool {
        self.enter += 1;
        self.skip
    }
    fn leave(&mut self, _: &dyn Node) -> bool {
        self.leave += 1;
        true
    }
}
/// 对节点列表各执行 skip=false/true 两次 accept，断言计数。
fn visit(nodes: &[Box<dyn Node>], counts: &[usize]) {
    assert_eq!(nodes.len(), counts.len());
    for (node, count) in nodes.iter().zip(counts) {
        for skip in [false, true] {
            let mut v = Counter {
                skip,
                ..Default::default()
            };
            assert!(node.accept(&mut v));
            let expected = if skip { 1 } else { *count };
            assert_eq!((v.enter, v.leave), (expected, expected));
        }
    }
}

/// 测试：验证 misc_visitor_cover 行为与 Go 对照一致。
#[test]
fn test_misc_visitor_cover() {
    visit(
        &[
            Box::new(AdminStmt::new(AdminStmtType::ShowDdl)),
            Box::new(DoStmt::default()),
            Box::new(ExplainStmt::new(false, Box::new(ShowStmt::default()))),
            Box::new(ShowStmt::default()),
        ],
        &[1, 1, 2, 1],
    );
}
/// 测试：验证 ddl_visitor_cover_misc 行为与 Go 对照一致。
#[test]
fn test_ddl_visitor_cover_misc() {
    let nodes = (0..10)
        .map(|_| Box::new(AdminStmt::new(AdminStmtType::CheckTable)) as Box<dyn Node>)
        .collect::<Vec<_>>();
    visit(&nodes, &[1; 10]);
}
/// 测试：验证 dml_vistor_cover 行为与 Go 对照一致。
#[test]
fn test_dml_vistor_cover() {
    visit(
        &[
            Box::new(DeleteStmt::default()),
            Box::new(DeleteStmt::default()),
            Box::new(SelectStmt::default()),
            Box::new(InsertStmt::default()),
            Box::new(SelectStmt::default()),
            Box::new(UpdateStmt::default()),
            Box::new(ShowStmt::default()),
            Box::new(DoStmt::default()),
            Box::new(InsertStmt::default()),
        ],
        &[1; 9],
    );
}

#[test]
fn recommend_index_return_result_restore_matches_go() {
    let statement = RecommendIndexStmt {
        action: RECOMMEND_INDEX_ACTION_RETURN.into(),
        sql: "select * from t where a=1".into(),
        options: vec![RecommendIndexOption {
            option: "max_num_index".into(),
            value: "1".into(),
        }],
        ..Default::default()
    };

    assert_eq!(
        statement.restore(),
        "RECOMMEND INDEX RETURN RESULT FOR 'select * from t where a=1' WITH MAX_NUM_INDEX = 1"
    );
    assert_eq!(
        RecommendIndexStmt {
            action: RECOMMEND_INDEX_ACTION_RETURN.into(),
            ..Default::default()
        }
        .restore(),
        "RECOMMEND INDEX RETURN RESULT FOR ''"
    );
}

/// 测试：验证 sensitive_statement 行为与 Go 对照一致。
#[test]
fn test_sensitive_statement() {
    assert_eq!(
        SetPwdStmt::current_user("secret", false).secure_text(),
        "set password"
    );
    assert_eq!(CreateUserStmt::default().secure_text(), "create user");
    assert_eq!(AlterUserStmt::default().secure_text(), "alter user");
    assert_eq!(
        GrantStmt {
            original_text: "GRANT SELECT IDENTIFIED BY 'secret'".into(),
            ..Default::default()
        }
        .secure_text(),
        "GRANT SELECT "
    );
    for value in [
        crate::sem::DropUserCommand,
        crate::sem::RevokeCommand,
        crate::sem::AlterTableCommand,
        crate::sem::CreateDatabaseCommand,
        crate::sem::CreateIndexCommand,
        crate::sem::CreateTableCommand,
        crate::sem::DropDatabaseCommand,
        crate::sem::DropIndexCommand,
        crate::sem::DropTableCommand,
        crate::sem::RenameTableCommand,
        crate::sem::TruncateTableCommand,
    ] {
        assert_ne!(value, crate::sem::UnknownCommand);
    }
}

/// 测试：验证 table_optimizer_hint_restore 行为与 Go 对照一致。
#[test]
fn test_table_optimizer_hint_restore() {
    let mut qualified = HintTable::new("test", "t1");
    qualified.qb_name = "sel_1".into();
    qualified.partitions = vec!["p0".into()];
    for (name, table, index, expected) in [
        (
            "skip_scan",
            HintTable::bare("t1"),
            "idx1",
            "SKIP_SCAN(`t1` `idx1`)",
        ),
        (
            "no_skip_scan",
            qualified,
            "idx1",
            "NO_SKIP_SCAN(`test`.`t1`@`sel_1` PARTITION(`p0`) `idx1`)",
        ),
        (
            "skip_scan",
            HintTable::bare("skip_scan"),
            "no_skip_scan",
            "SKIP_SCAN(`skip_scan` `no_skip_scan`)",
        ),
    ] {
        let hint = TableOptimizerHint {
            hint_name: name.into(),
            tables: vec![table],
            indexes: vec![index.into()],
            ..Default::default()
        };
        assert_eq!(hint.restore().unwrap(), expected);
    }
    for name in [
        "use_index",
        "force_index",
        "ignore_index",
        "order_index",
        "no_order_index",
        "index_lookup_pushdown",
    ] {
        let hint = TableOptimizerHint {
            hint_name: name.into(),
            tables: vec![HintTable::new("test", "t1")],
            indexes: vec!["c1".into()],
            ..Default::default()
        };
        assert_eq!(
            hint.restore().unwrap(),
            format!("{}(`test`.`t1` `c1`)", name.to_uppercase())
        );
    }
    let mut table = HintTable::bare("t1");
    table.qb_name = "sel1".into();
    table.partitions = vec!["p0".into(), "p1".into()];
    assert_eq!(
        TableOptimizerHint {
            hint_name: "use_index".into(),
            tables: vec![table],
            indexes: vec!["c1".into()],
            ..Default::default()
        }
        .restore()
        .unwrap(),
        "USE_INDEX(`t1`@`sel1` PARTITION(`p0`, `p1`) `c1`)"
    );
    let leading = LeadingList::new(vec![
        LeadingItem::table(HintTable::bare("t1")),
        LeadingItem::list(LeadingList::new(vec![
            LeadingItem::table(HintTable::bare("c1")),
            LeadingItem::table(HintTable::bare("t2")),
        ])),
    ]);
    assert_eq!(
        TableOptimizerHint {
            hint_name: "leading".into(),
            qb_name: "sel1".into(),
            data: HintData::Leading(leading),
            ..Default::default()
        }
        .restore()
        .unwrap(),
        "LEADING(@`sel1` `t1`, (`c1`, `t2`))"
    );
    let cases = [
        (
            "max_execution_time",
            HintData::Unsigned(3000),
            "MAX_EXECUTION_TIME(3000)",
        ),
        ("nth_plan", HintData::Signed(10), "NTH_PLAN(10)"),
        (
            "memory_quota",
            HintData::Signed(1_073_741_824),
            "MEMORY_QUOTA(1024 MB)",
        ),
        ("use_toja", HintData::Boolean(true), "USE_TOJA(TRUE)"),
        (
            "use_cascades",
            HintData::Boolean(false),
            "USE_CASCADES(FALSE)",
        ),
        (
            "query_type",
            HintData::Name("olap".into()),
            "QUERY_TYPE(OLAP)",
        ),
        (
            "resource_group",
            HintData::Name("rg1".into()),
            "RESOURCE_GROUP(RG1)",
        ),
    ];
    for (name, data, want) in cases {
        assert_eq!(
            TableOptimizerHint {
                hint_name: name.into(),
                data,
                ..Default::default()
            }
            .restore()
            .unwrap(),
            want
        );
    }
    assert_eq!(
        TableOptimizerHint {
            hint_name: "hash_agg".into(),
            ..Default::default()
        }
        .restore()
        .unwrap(),
        "HASH_AGG()"
    );

    assert_eq!(
        TableOptimizerHint {
            hint_name: "read_from_storage".into(),
            data: HintData::Name("tiflash".into()),
            tables: vec![HintTable::bare("t1"), HintTable::bare("t2")],
            ..Default::default()
        }
        .restore()
        .unwrap(),
        "READ_FROM_STORAGE(TIFLASH[`t1`, `t2`])"
    );
    assert_eq!(
        TableOptimizerHint {
            hint_name: "qb_name".into(),
            qb_name: "sel1".into(),
            tables: vec![HintTable::bare("t1"), HintTable::bare("t2")],
            ..Default::default()
        }
        .restore()
        .unwrap(),
        "QB_NAME(`sel1`, `t1`. `t2`)"
    );
}

/// 测试：验证 brie_secure_text 行为与 Go 对照一致。
#[test]
fn test_brie_secure_text() {
    let cases = [
        (
            BrieKind::Restore,
            "local:///tmp/br01",
            "RESTORE DATABASE * FROM 'local:///tmp/br01'",
        ),
        (
            BrieKind::Backup,
            "s3://bucket/prefix?region=us-west-2",
            "BACKUP DATABASE * TO 's3://bucket/prefix?region=us-west-2'",
        ),
        (
            BrieKind::Backup,
            "s3://bucket/prefix?access-key=abcdefghi&secret-access-key=123&force-path-style=true",
            "BACKUP DATABASE * TO 's3://bucket/prefix?access-key=xxxxxx&force-path-style=true&secret-access-key=xxxxxx'",
        ),
        (
            BrieKind::Backup,
            "gcs://bucket/prefix?access-key=irrelevant&credentials-file=/home/user/secrets.txt",
            "BACKUP DATABASE * TO 'gcs://bucket/prefix?credentials-file=xxxxxx'",
        ),
        (
            BrieKind::Backup,
            r#"s3://bucket/prefix?sse-kms-context={"tenant":"a&region=private-context-value"}"#,
            "BACKUP DATABASE * TO 's3://bucket/prefix'",
        ),
        (
            BrieKind::Backup,
            "azure://c/p?account-name=a&sas-token=sv=2020-08-04&ss=b&sig=SECRETSIG",
            "BACKUP DATABASE * TO 'azure://c/p?account-name=a&sas-token=xxxxxx'",
        ),
    ];
    for (kind, storage, want) in cases {
        assert_eq!(
            BRIEStmt {
                kind,
                storage: storage.into(),
                ..Default::default()
            }
            .secure_text(),
            want
        );
    }
}

/// 测试：验证 compact_table_stmt_restore 行为与 Go 对照一致。
#[test]
fn test_compact_table_stmt_restore() {
    for (table, replica_kind, want) in [
        (
            "`abc`",
            CompactReplicaKind::TiFlash,
            "ALTER TABLE `abc` COMPACT TIFLASH REPLICA",
        ),
        (
            "`abc`",
            CompactReplicaKind::All,
            "ALTER TABLE `abc` COMPACT",
        ),
        (
            "`test`.`abc`",
            CompactReplicaKind::All,
            "ALTER TABLE `test`.`abc` COMPACT",
        ),
    ] {
        assert_eq!(
            CompactTableStmt {
                table: table.into(),
                replica_kind,
                ..Default::default()
            }
            .restore(),
            want
        );
    }
}

/// 测试：验证 plan_replayer_stmt_restore 行为与 Go 对照一致。
#[test]
fn test_plan_replayer_stmt_restore() {
    assert_eq!(
        PlanReplayerStmt {
            statement: Some("SELECT * FROM `t` WHERE `a`>10".into()),
            analyze: true,
            ..Default::default()
        }
        .restore(),
        "PLAN REPLAYER DUMP EXPLAIN ANALYZE SELECT * FROM `t` WHERE `a`>10"
    );
    assert_eq!(
        PlanReplayerStmt::dump_statements(false, ["SELECT * FROM t1", "SELECT * FROM t2"])
            .restore(),
        "PLAN REPLAYER DUMP EXPLAIN ('SELECT * FROM t1', 'SELECT * FROM t2')"
    );
    assert_eq!(
        PlanReplayerStmt::load("test").restore(),
        "PLAN REPLAYER LOAD 'test'"
    );
    assert_eq!(
        PlanReplayerStmt::capture("sql", "plan").restore(),
        "PLAN REPLAYER CAPTURE 'sql' 'plan'"
    );
    assert_eq!(
        PlanReplayerStmt::remove("sql", "plan").restore(),
        "PLAN REPLAYER CAPTURE REMOVE 'sql' 'plan'"
    );
}

/// 测试：验证 redact_url 行为与 Go 对照一致。
#[test]
fn test_redact_url() {
    let cases = [
        ("", ""),
        (":", ":"),
        ("http://", "http:"),
        (
            "s3://bucket/%41 path?region=us",
            "s3://bucket/A%20path?region=us",
        ),
        ("s3://bucket/%41?region=us", "s3://bucket/%41?region=us"),
        (
            "s3://FAKE_AST_USER:FAKE_AST_PASS@bucket/path%zz?access-key=FAKE_AST_AK",
            crate::misc::InvalidURLPlaceholder,
        ),
        (
            "s3://FAKE_AST_USER:FAKE_AST_PASS@bucket/path?Access_Key=FAKE_AST_AK&other-key=benign",
            "s3://bucket/path?Access_Key=xxxxxx",
        ),
        (
            "azure://FAKE_AST_USER:FAKE_AST_PASS@bucket/path?SAS_Token=FAKE_AST_SAS&account-name=benign",
            "azure://bucket/path?SAS_Token=xxxxxx&account-name=benign",
        ),
        ("~/file", "~/file"),
        ("/data/my files/100%off#name", "/data/my files/100%off#name"),
        (
            "s3://bucket/%zz?sse-kms-context=%7B%22tenant%22%3A%22context-value%22%7D",
            "(invalid URL)",
        ),
        ("gs://bucket/file", "gs://bucket/file"),
        (
            "gs://bucket/file?storage-class=NEARLINE&predefined-acl=private&unknown=secret",
            "gs://bucket/file?predefined-acl=private&storage-class=NEARLINE",
        ),
        (
            "gcs://bucket/file?storage-class=COLDLINE&predefined-acl=private&credentials-file=secret",
            "gcs://bucket/file?credentials-file=xxxxxx&predefined-acl=private&storage-class=COLDLINE",
        ),
        (
            "GS://user:pass@bucket/file?Credentials_File=first-secret&Credentials_File=second-secret&EndPoint=https%3A%2F%2Fuser%3Apass%40host%2F%3Fsig%3Dsecret#fragment",
            "gs://bucket/file?Credentials_File=xxxxxx&EndPoint=xxxxxx",
        ),
        (
            "gcs://bucket/file?endpoint=first-secret&endpoint=second-secret&storage-class=STANDARD",
            "gcs://bucket/file?endpoint=xxxxxx&storage-class=STANDARD",
        ),
        ("gs://bucket/file?access-key=123", "gs://bucket/file"),
        ("gs://bucket/file?secret-access-key=123", "gs://bucket/file"),
        (
            "gcs://user:pass@bucket/file?credentials-file=secret#fragment",
            "gcs://bucket/file?credentials-file=xxxxxx",
        ),
        (
            "file:///tmp/backup?token=secret#fragment",
            "file:///tmp/backup",
        ),
        (
            "local:///tmp/backup?token=secret#fragment",
            "local:///tmp/backup",
        ),
        (
            "hdfs://user:pass@host/backup?token=secret#fragment",
            "hdfs://host/backup",
        ),
        ("noop:///?token=secret#fragment", "noop:///"),
        (
            "https://user:pass@host/backup?token=secret#fragment",
            "https://host/backup",
        ),
        ("/tmp/backup?token=secret#fragment", "/tmp/backup"),
        ("gcs://bucket/file?token=secret%zz", "gcs://bucket/file"),
        ("GCS://bucket/file#fragment", "gcs://bucket/file"),
        ("gcs://bucket/file?", "gcs://bucket/file"),
        ("local:///tmp/backup?", "local:///tmp/backup"),
        ("s3://bucket/file", "s3://bucket/file"),
        ("s3://bucket/file?other-key=123", "s3://bucket/file"),
        (
            "s3://bucket/file?acl=private&force-path-style=true&provider=aws&region=us-east-1&sse=AES256&storage-class=STANDARD",
            "s3://bucket/file?acl=private&force-path-style=true&provider=aws&region=us-east-1&sse=AES256&storage-class=STANDARD",
        ),
        (
            "ks3://bucket/file?region=us-east-1&unknown-key=secret",
            "ks3://bucket/file?region=us-east-1",
        ),
        (
            "oss://bucket/file?provider=alibaba&access-key-typo=secret",
            "oss://bucket/file?provider=alibaba",
        ),
        (
            "azure://container/file?account-name=a&unknown-key=secret",
            "azure://container/file?account-name=a",
        ),
        (
            "azblob://container/file?access-tier=Hot&secret-name&%73ig=secret",
            "azblob://container/file?access-tier=Hot",
        ),
        (
            "S3://bucket/file?Region=us-east-1&Force_Path_Style=true&Region=us-west-2&unknown=secret",
            "s3://bucket/file?Force_Path_Style=true&Region=us-east-1&Region=us-west-2",
        ),
        (
            "s3://bucket/file?region=us-east-1&session-token=secret&session-token=another#fragment-secret",
            "s3://bucket/file?region=us-east-1&session-token=xxxxxx",
        ),
        (
            "s3://bucket/file?sse-kms-context=%7B%22tenant%22%3A%22context-value%22%7D",
            "s3://bucket/file?sse-kms-context=xxxxxx",
        ),
        (
            r##"s3://bucket/file?sse-kms-context={"tenant":"#context-value"}"##,
            "s3://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse=aws:kms&sse-kms-context={"tenant":"a&private-context-value"}"##,
            "s3://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse=aws:kms&sse-kms-context={"tenant":"x&y"}"##,
            "s3://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse-kms-context={"a":"x&region=private-context-value"}"##,
            "s3://bucket/file",
        ),
        (
            r##"ks3://bucket/file?sse-kms-context={"a":"x&region=private-context-value"}"##,
            "ks3://bucket/file",
        ),
        (
            r##"oss://bucket/file?SSE_KMS_CONTEXT={"a":"x&provider=private-context-value"}"##,
            "oss://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse=aws:kms&sse-kms-context={"tenant":"a;x&private-context-value"}"##,
            "s3://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse=aws:kms&sse-kms-context={"tenant":"a%zz&private-context-value"}"##,
            "s3://bucket/file",
        ),
        (
            "s3://bucket/file?SSE_KMS_CONTEXT=%7B%7D&SSE_KMS_CONTEXT=%7B%22a%22%3A%22b%22%7D",
            "s3://bucket/file?SSE_KMS_CONTEXT=xxxxxx",
        ),
        (
            r##"s3://bucket/file?sse-kms-context=%7B%7D&sse-kms-context={"a":"x&region=private-context-value"}"##,
            "s3://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse-kms-context={"a":"x&region=private-context-value"}&sse-kms-context=%7B%7D"##,
            "s3://bucket/file",
        ),
        (
            r##"s3://bucket/file?sse-kms-context=%7B%7D&SSE_KMS_CONTEXT={"a":"x&region=private-context-value"}"##,
            "s3://bucket/file",
        ),
        (
            "s3://bucket/file?sse-kms-context=%7B%22a%22%3A%22x%26region%3Dprivate-context-value%22%7D&region=us-east-1",
            "s3://bucket/file?region=us-east-1&sse-kms-context=xxxxxx",
        ),
        (
            "s3://bucket/file?access-key=123",
            "s3://bucket/file?access-key=xxxxxx",
        ),
        (
            "s3://bucket/file?secret-access-key=123",
            "s3://bucket/file?secret-access-key=xxxxxx",
        ),
        (
            "s3://bucket/file?external-id=tenant-123&role-arn=role&profile=default",
            "s3://bucket/file?external-id=tenant-123&profile=default&role-arn=role",
        ),
        (
            "ks3://bucket/file?access-key=123",
            "ks3://bucket/file?access-key=xxxxxx",
        ),
        (
            "ks3://bucket/file?secret-access-key=123",
            "ks3://bucket/file?secret-access-key=xxxxxx",
        ),
        (
            "tos://bucket/file?region=cn-beijing&session-token=fake",
            "tos://bucket/file?region=cn-beijing&session-token=xxxxxx",
        ),
        (
            "oss://bucket/file?access-key=123",
            "oss://bucket/file?access-key=xxxxxx",
        ),
        (
            "oss://bucket/file?secret-access-key=123",
            "oss://bucket/file?secret-access-key=xxxxxx",
        ),
        (
            "s3://bucket/file?access_key=123",
            "s3://bucket/file?access_key=xxxxxx",
        ),
        (
            "s3://bucket/file?secret_access_key=123",
            "s3://bucket/file?secret_access_key=xxxxxx",
        ),
        (
            "azure://bucket/file?sas-token=123",
            "azure://bucket/file?sas-token=xxxxxx",
        ),
        (
            "azure://c/p?account-name=a&sas-token=sv=2020-08-04&ss=b&sig=SECRETSIG",
            "azure://c/p?account-name=a&sas-token=xxxxxx",
        ),
        (
            "azblob://c/p?account-name=a&sas-token=sv=2020-08-04&ss=b&sig=SECRETSIG",
            "azblob://c/p?account-name=a&sas-token=xxxxxx",
        ),
        (
            "azblob://container/file?sas-token=123",
            "azblob://container/file?sas-token=xxxxxx",
        ),
        (
            "azure://container/file?account-name=test&sas_token=123",
            "azure://container/file?account-name=test&sas_token=xxxxxx",
        ),
        (
            "azure://container/file?account-name=test&account-key=123",
            "azure://container/file?account-key=xxxxxx&account-name=test",
        ),
        (
            "azure://container/file?access-tier=Hot&account-name=test&encryption-scope=scope",
            "azure://container/file?access-tier=Hot&account-name=test&encryption-scope=scope",
        ),
        (
            "azblob://container/file?encryption-key=123",
            "azblob://container/file?encryption-key=xxxxxx",
        ),
        (
            "azure://container/file?account_key=123&encryption_key=456",
            "azure://container/file?account_key=xxxxxx&encryption_key=xxxxxx",
        ),
        (
            "azure://container/file?account-name=acct&endpoint=https%3A%2F%2Facct.blob.core.windows.net%2F%3Fsv%3D2023-11-03%26sig%3Dsecret&sas-token=token",
            "azure://container/file?account-name=acct&endpoint=xxxxxx&sas-token=xxxxxx",
        ),
        (
            "azblob://container/file?EndPoint=https%3A%2F%2Facct.blob.core.windows.net%2F%3Fsig%3Dsecret&access-tier=Hot",
            "azblob://container/file?EndPoint=xxxxxx&access-tier=Hot",
        ),
        (
            "azure://container/file?endpoint=https%3A%2F%2Facct.blob.core.windows.net",
            "azure://container/file?endpoint=xxxxxx",
        ),
        (
            "azure://container/file?endpoint=https%3A%2F%2Facct.blob.core.windows.net%2F%25zz%3Fsig%3Dsecret",
            "azure://container/file?endpoint=xxxxxx",
        ),
        (
            "azblob://container/file?endpoint=first-secret&endpoint=second-secret",
            "azblob://container/file?endpoint=xxxxxx",
        ),
        (
            "s3://bucket/file?endpoint=https%3A%2F%2Fs3.example.com",
            "s3://bucket/file?endpoint=xxxxxx",
        ),
        (
            "ks3://bucket/file?endpoint=https%3A%2F%2Fuser%3Apass%40host%2F%3Fsig%3Dsecret",
            "ks3://bucket/file?endpoint=xxxxxx",
        ),
        (
            "oss://bucket/file?EndPoint=first-secret&EndPoint=second-secret",
            "oss://bucket/file?EndPoint=xxxxxx",
        ),
        ("s3://user:pass@b/p?region=r", "s3://b/p?region=r"),
        ("gs://user:pass@bucket/file", "gs://bucket/file"),
    ];
    for (input, want) in cases {
        assert_eq!(redact_url(input), want, "{input}");
    }
}

/// 测试：验证 add_query_watch_stmt_restore 行为与 Go 对照一致。
#[test]
fn test_add_query_watch_stmt_restore() {
    let cases = [
        (
            vec![
                QueryWatchOption::kill(),
                QueryWatchOption::sql_text_exact("select * from test.t2"),
            ],
            "QUERY WATCH ADD ACTION = KILL SQL TEXT EXACT TO 'select * from test.t2'",
        ),
        (
            vec![
                QueryWatchOption::resource_group("rg1"),
                QueryWatchOption {
                    option_type: QueryWatchOptionType::Watch,
                    value: "SQL TEXT SIMILAR TO 'select * from test.t2'".into(),
                },
            ],
            "QUERY WATCH ADD RESOURCE GROUP `rg1` SQL TEXT SIMILAR TO 'select * from test.t2'",
        ),
        (
            vec![
                QueryWatchOption::resource_group("rg1"),
                QueryWatchOption::cooldown(),
                QueryWatchOption {
                    option_type: QueryWatchOptionType::Watch,
                    value: "PLAN DIGEST 'd08bc3'".into(),
                },
            ],
            "QUERY WATCH ADD RESOURCE GROUP `rg1` ACTION = COOLDOWN PLAN DIGEST 'd08bc3'",
        ),
        (
            vec![
                QueryWatchOption {
                    option_type: QueryWatchOptionType::Action,
                    value: "SWITCH_GROUP(`rg1`)".into(),
                },
                QueryWatchOption::sql_text_exact("select * from test.t1"),
            ],
            "QUERY WATCH ADD ACTION = SWITCH_GROUP(`rg1`) SQL TEXT EXACT TO 'select * from test.t1'",
        ),
    ];
    for (options, want) in cases {
        assert_eq!(AddQueryWatchStmt { options }.restore(), want);
    }
}

/// 构造仅填充 string_value 的 TrafficOption 测试辅助。
fn option(option_type: TrafficOptionType, value: &str) -> TrafficOption {
    TrafficOption {
        option_type,
        string_value: value.into(),
        uint_value: 0,
        float_value: String::new(),
        bool_value: false,
    }
}
/// 测试：验证 redact_traffic_stmt 行为与 Go 对照一致。
#[test]
fn test_redact_traffic_stmt() {
    let dir = "s3://bucket/prefix?access-key=abcdefghi&secret-access-key=123&force-path-style=true";
    assert_eq!(
        TrafficStmt {
            operation: TrafficOpType::Capture,
            directory: dir.into(),
            options: vec![option(TrafficOptionType::Duration, "1m")]
        }
        .secure_text(),
        "TRAFFIC CAPTURE TO 's3://bucket/prefix?access-key=xxxxxx&force-path-style=true&secret-access-key=xxxxxx' DURATION = '1m'"
    );
    assert_eq!(
        TrafficStmt {
            operation: TrafficOpType::Replay,
            directory: dir.into(),
            options: vec![
                option(TrafficOptionType::Username, "root"),
                option(TrafficOptionType::Password, "123456")
            ]
        }
        .secure_text(),
        "TRAFFIC REPLAY FROM 's3://bucket/prefix?access-key=xxxxxx&force-path-style=true&secret-access-key=xxxxxx' USER = 'root' PASSWORD = 'xxxxxx'"
    );
}

/// 测试：验证 set_pwd_stmt_secure_text 行为与 Go 对照一致。
#[test]
fn test_set_pwd_stmt_secure_text() {
    for (stmt, want) in [
        (SetPwdStmt::current_user("x", false), "set password"),
        (
            SetPwdStmt::current_user("x", true),
            "set password RETAIN CURRENT PASSWORD",
        ),
        (
            SetPwdStmt::named("u", "%", "x", false),
            "set password for user u@%",
        ),
        (
            SetPwdStmt::named("u", "%", "x", true),
            "set password for user u@% RETAIN CURRENT PASSWORD",
        ),
    ] {
        assert_eq!(stmt.secure_text(), want);
    }
}

#[test]
fn port_e2f259adf7_lm_hint_restore() {
    for (qb_name, columns, expected) in [
        ("", vec!["c1", "c2"], "TIFLASH_LM_FILTER(`t1`, `c1`, `c2`)"),
        (
            "sel_1",
            vec!["c1"],
            "TIFLASH_LM_FILTER(@`sel_1` `t1`, `c1`)",
        ),
    ] {
        let hint = TableOptimizerHint {
            hint_name: "tiflash_lm_filter".into(),
            qb_name: qb_name.into(),
            tables: vec![HintTable {
                table_name: "t1".into(),
                ..Default::default()
            }],
            indexes: columns.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        };
        assert_eq!(hint.restore().unwrap(), expected);
    }
}

#[test]
fn port_cb395494e6_storage_context_redaction() {
    for (raw, expected) in [
        (
            r##"s3://bucket/prefix?sse-kms-context={"tenant":"#context-value"}"##,
            "s3://bucket/prefix",
        ),
        (
            r#"s3://bucket/prefix?sse=aws:kms&sse-kms-context={"tenant":"a&private-context-value"}"#,
            "s3://bucket/prefix",
        ),
        (
            r#"s3://bucket/prefix?sse=aws:kms&sse-kms-context={"tenant":"a;x&private-context-value"}"#,
            "s3://bucket/prefix",
        ),
        (
            "s3://bucket/%zz?sse-kms-context=%7B%22tenant%22%3A%22context-value%22%7D",
            crate::misc::InvalidURLPlaceholder,
        ),
        (
            "s3://user:pass@bucket/prefix?region=us-west-2",
            "s3://bucket/prefix?region=us-west-2",
        ),
        (
            "s3://bucket/file?SSE_KMS_CONTEXT=%7B%7D&SSE_KMS_CONTEXT=%7B%22a%22%3A%22b%22%7D",
            "s3://bucket/file?SSE_KMS_CONTEXT=xxxxxx",
        ),
        ("gs://user:pass@bucket/file", "gs://bucket/file"),
        ("/data/my files/100%off#name", "/data/my files/100%off#name"),
    ] {
        assert_eq!(redact_url(raw), expected);
        let statement = BRIEStmt {
            kind: BrieKind::Backup,
            storage: raw.into(),
            ..Default::default()
        };
        assert_eq!(
            statement.secure_text(),
            format!("BACKUP DATABASE * TO '{expected}'")
        );
        assert_eq!(statement.storage, raw);
    }

    assert_eq!(
        redact_url("s3://bucket/a?region=us&sse-kms-context=%7B%22k%22%3A%22%5Cud800%22%7D"),
        "s3://bucket/a?region=us&sse-kms-context=xxxxxx"
    );
    assert_eq!(
        redact_url("s3://bucket/a?region=us&sse-kms-context=%7B%22k%22%3A%22%ff%22%7D"),
        "s3://bucket/a"
    );

    for raw in [
        "s3://user:pass@bucket/a?sse-kms-context=%7B%22secret%22%3A%22value%22%7D&region=us#secret-fragment",
        "S3://bucket/a?SSE_KMS_CONTEXT=%7B%7D",
        "ks3://bucket/a?sse-kms-context={\"secret\":\"a&secret-value\"}",
        "oss://bucket/a?sse-kms-context=%zz&secret-value=exposed",
        "s3://bucket/a?sse-kms-context={\"secret\":\"a#secret-value\"}",
    ] {
        let redacted = redact_url(raw);
        for secret in [
            "user",
            "pass",
            "secret-value",
            "secret-fragment",
            "%22secret%22",
            "exposed",
        ] {
            assert!(!redacted.contains(secret), "{redacted}");
        }
    }
    assert_eq!(
        redact_url("s3://bucket/%zz?access-key=secret"),
        crate::misc::InvalidURLPlaceholder
    );
    assert_eq!(redact_url("/path with % chars"), "/path with % chars");
    assert_eq!(
        redact_url("https://user:pass@host/a?visible=x#fragment"),
        "https://host/a"
    );
}

fn port_af11710fe4_compare() -> crate::CompareMaterializedViewStmt {
    crate::CompareMaterializedViewStmt {
        ViewName: Some(crate::TableName {
            Schema: crate::NewCIStr("test"),
            Name: crate::NewCIStr("mv"),
            ..Default::default()
        }),
        AsOf: Some(crate::AsOfClause {
            TsExpr: crate::ExprNode::Value("2026-05-21 10:00:00".into()),
        }),
        OutputTable: Some(crate::TableName {
            Schema: crate::NewCIStr("test"),
            Name: crate::NewCIStr("mv_diff"),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn port_af11710fe4_compare_restore_and_stmt_contract() {
    use crate::ast::StmtNode;
    let mut stmt = port_af11710fe4_compare();
    let contract: &dyn StmtNode = &stmt;
    assert_eq!(contract.SEMCommand(), "COMPARE MATERIALIZED VIEW");
    assert_eq!(
        stmt.restore().unwrap(),
        "COMPARE MATERIALIZED VIEW `test`.`mv` AS OF TIMESTAMP _UTF8MB4'2026-05-21 10:00:00' OUTPUT INTO TABLE `test`.`mv_diff`"
    );
    assert_eq!(
        crate::sql_restore::restore_node(&stmt).unwrap(),
        stmt.restore().unwrap()
    );
    assert_eq!(
        crate::ast::GetStmtLabel(&crate::ast::StatementKind::CompareMaterializedView),
        "CompareMaterializedView"
    );
    stmt.OutputTable = None;
    assert!(!stmt.restore().unwrap().contains("OUTPUT"));
    stmt.AsOf = None;
    assert_eq!(
        stmt.restore().unwrap(),
        "COMPARE MATERIALIZED VIEW `test`.`mv`"
    );
    stmt.ViewName = None;
    assert!(
        stmt.restore()
            .unwrap_err()
            .contains("CompareMaterializedViewStmt.ViewName")
    );
}

#[test]
fn port_af11710fe4_show_sem_limits_and_restore() {
    use crate::ShowStmtType::*;
    use crate::sem::SEMCommand;
    for (tp, command, expected, limit) in [
        (
            CreateMaterializedView,
            "SHOW CREATE MATERIALIZED VIEW",
            "SHOW CREATE MATERIALIZED VIEW `mv`",
            false,
        ),
        (
            CreateMaterializedViewLog,
            "SHOW CREATE MATERIALIZED VIEW LOG",
            "SHOW CREATE MATERIALIZED VIEW LOG ON `mv`",
            false,
        ),
        (
            MaterializedViews,
            "SHOW MATERIALIZED VIEWS",
            "SHOW MATERIALIZED VIEWS",
            true,
        ),
        (
            MaterializedViewLogs,
            "SHOW MATERIALIZED VIEW LOGS",
            "SHOW MATERIALIZED VIEW LOGS",
            true,
        ),
        (
            MaterializedViewRemainLogs,
            "SHOW MATERIALIZED VIEW REMAIN_LOGS",
            "SHOW MATERIALIZED VIEW `mv` REMAIN_LOGS",
            false,
        ),
        (
            MaterializedViewLogWaitPurge,
            "SHOW MATERIALIZED VIEW LOG WAIT_PURGE",
            "SHOW MATERIALIZED VIEW LOG ON `mv` WAIT_PURGE",
            false,
        ),
    ] {
        let stmt = crate::ShowStmt {
            Tp: tp,
            Table: Some(crate::TableName {
                Name: crate::NewCIStr("mv"),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(stmt.sem_command(), command);
        assert_eq!(stmt.NeedLimitRSRow(), limit);
        assert_eq!(crate::sql_restore::restore_node(&stmt).unwrap(), expected);
        if !limit {
            let missing = crate::ShowStmt {
                Tp: tp,
                ..Default::default()
            };
            assert!(
                missing
                    .restore_materialized()
                    .unwrap_err()
                    .contains("ShowStmt.MATERIALIZED VIEW")
            );
        }
    }
}

#[derive(Default)]
struct PortAf11710fe4Visitor {
    events: Vec<String>,
    skip: bool,
    stop: bool,
}
impl Visitor for PortAf11710fe4Visitor {
    fn enter_embedded(&mut self, value: &dyn std::any::Any) -> bool {
        if value.is::<crate::AsOfClause>() {
            self.events.push("asof".into());
        }
        false
    }
    fn enter(&mut self, node: &dyn Node) -> bool {
        self.events.push(
            if node.as_any().is::<crate::CompareMaterializedViewStmt>() {
                "compare"
            } else {
                "expr"
            }
            .into(),
        );
        self.skip
    }
    fn leave(&mut self, _: &dyn Node) -> bool {
        !self.stop
    }
    fn enter_table_name(&mut self, table: &crate::TableName) -> bool {
        self.events.push(table.Name.O.clone());
        false
    }
    fn leave_table_name(&mut self, _: &crate::TableName) -> bool {
        !self.stop
    }
}
impl crate::InPlaceVisitor for PortAf11710fe4Visitor {
    fn enter(&mut self, node: &mut dyn Node) -> bool {
        self.events.push(
            if node.as_any().is::<crate::CompareMaterializedViewStmt>() {
                "compare"
            } else {
                "expr"
            }
            .into(),
        );
        self.skip
    }
    fn leave(&mut self, _: &mut dyn Node) -> bool {
        !self.stop
    }
    fn enter_table_name(&mut self, table: &mut crate::TableName) -> bool {
        self.events.push(table.Name.O.clone());
        table.Name = crate::NewCIStr(&format!("{}_visited", table.Name.O));
        false
    }
    fn leave_table_name(&mut self, _: &mut crate::TableName) -> bool {
        !self.stop
    }
    fn enter_embedded(&mut self, value: &mut dyn std::any::Any) -> bool {
        if let Some(as_of) = value.downcast_mut::<crate::AsOfClause>() {
            self.events.push("asof".into());
            as_of.TsExpr = crate::ExprNode::Value("2026-06-01".into());
        }
        false
    }
}

#[test]
fn port_af11710fe4_compare_visitors_order_skip_stop_and_writeback() {
    for (skip, stop, expected, ok) in [
        (
            false,
            false,
            vec!["compare", "mv", "asof", "expr", "mv_diff"],
            true,
        ),
        (true, false, vec!["compare"], true),
        (false, true, vec!["compare", "mv"], false),
    ] {
        let mut stmt = port_af11710fe4_compare();
        let mut immutable = PortAf11710fe4Visitor {
            skip,
            stop,
            ..Default::default()
        };
        assert_eq!(stmt.accept(&mut immutable), ok);
        assert_eq!(immutable.events, expected);
        let mut mutable = PortAf11710fe4Visitor {
            skip,
            stop,
            ..Default::default()
        };
        assert_eq!(stmt.accept_in_place(&mut mutable), ok);
        assert_eq!(mutable.events, expected);
        if !skip && !stop {
            assert_eq!(stmt.ViewName.unwrap().Name.O, "mv_visited");
            assert_eq!(stmt.OutputTable.unwrap().Name.O, "mv_diff_visited");
            assert_eq!(
                stmt.AsOf.unwrap().TsExpr,
                crate::ExprNode::Value("2026-06-01".into())
            );
        }
    }
    let mut empty = crate::CompareMaterializedViewStmt::default();
    assert!(empty.accept(&mut Counter::default()));
    assert!(empty.accept_in_place(&mut PortAf11710fe4Visitor::default()));
}
