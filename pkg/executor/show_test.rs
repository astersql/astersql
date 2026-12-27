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

// `SHOW CREATE DATABASE` 及相关辅助函数的单元测试。
//
// 覆盖标识符转义、非默认 collation 输出、utf8mb4 默认校对规则判断，
// 以及将 `information_schema` 挪到库名列表前端的行为。

use crate::show::{
    ConstructResultOfShowCreateDatabase, CreateDatabaseInput, FillOneImportJobInfo, ImportJobInfo,
    ShowValue, getDefaultCollate, isUTF8MB4AndDefaultCollation, moveInfoSchemaToFront,
};
use std::time::{Duration, SystemTime};

#[test]
/// 反引号转义库名/策略名，并在非默认 collation 时发出 CHARACTER SET 子句。
fn show_create_database_escapes_names_and_emits_non_default_collation() {
    let sql = ConstructResultOfShowCreateDatabase(&CreateDatabaseInput {
        read_only: true,
        name: "db`name".into(),
        if_not_exists: true,
        charset: "utf8mb4".into(),
        collation: "utf8mb4_general_ci".into(),
        placement_policy: Some("p`1".into()),
    })
    .unwrap();
    assert_eq!(
        sql,
        "CREATE DATABASE IF NOT EXISTS `db``name` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci */ /*T![placement] PLACEMENT POLICY=`p``1` */ /* READ ONLY = 1 */"
    );
    assert_eq!(getDefaultCollate("UTF8MB4"), "utf8mb4_bin");
    assert_eq!(
        isUTF8MB4AndDefaultCollation("utf8mb4", "UTF8MB4_BIN").unwrap(),
        (true, true)
    );
    let mut databases = vec!["test".into(), "information_schema".into(), "mysql".into()];
    moveInfoSchemaToFront(&mut databases);
    assert_eq!(databases[0], "information_schema");
}

#[test]
fn finished_import_job_uses_end_time_as_update_time() {
    let end_time = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
    let stale_update_time = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
    let mut rows = Vec::new();
    FillOneImportJobInfo(
        &mut rows,
        &ImportJobInfo {
            status: "finished".into(),
            end_time: Some(end_time),
            update_time: Some(stale_update_time),
            ..ImportJobInfo::default()
        },
        None,
    );

    assert_eq!(
        rows[0][14],
        ShowValue::String("20.000000000".into()),
        "Go pins a finished job's displayed update time to its end time"
    );
}

#[test]
fn import_job_byte_sizes_match_go_units_format() {
    let mut rows = Vec::new();
    FillOneImportJobInfo(
        &mut rows,
        &ImportJobInfo {
            source_file_size: Some(100_000),
            ..ImportJobInfo::default()
        },
        None,
    );

    assert_eq!(rows[0][7], ShowValue::String("97.66KiB".into()));
}

#[test]
fn test_show_create_table_formatter_receives_owning_database() {
    use crate::show::{
        ConstructResultOfShowCreateTable, CreateTableInput, ShowCreateFormatter, ShowResult,
        TableInfo, TableKind,
    };

    struct Formatter;
    impl ShowCreateFormatter for Formatter {
        fn FormatCreateTable(&self, input: &CreateTableInput) -> ShowResult<String> {
            assert!(!input.if_not_exists);
            Ok(format!(
                "{}.{}",
                input.database.as_deref().unwrap(),
                input.table.name
            ))
        }

        fn FormatCreateSequence(&self, _: &CreateTableInput) -> ShowResult<String> {
            unreachable!()
        }

        fn FormatCreateView(&self, _: &CreateTableInput) -> ShowResult<String> {
            unreachable!()
        }
    }

    let table = TableInfo {
        id: 1,
        name: "t".into(),
        kind: TableKind::BaseTable,
        temporary: false,
    };
    assert_eq!(
        ConstructResultOfShowCreateTable(&Formatter, "Owner", &table).unwrap(),
        "Owner.t"
    );
}

#[test]
#[allow(non_snake_case)]
fn TestFillOneImportJobInfo() {
    use astersql_dxf_framework_proto as proto;
    use astersql_dxf_importinto::taskinfo::RuntimeInfo;

    let mut job = ImportJobInfo {
        update_time: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10)),
        ..Default::default()
    };
    let mut rows = Vec::new();
    FillOneImportJobInfo(&mut rows, &job, None);
    for column in [8, 11, 12] {
        assert_eq!(rows[0][column], ShowValue::Null);
    }
    let mut runtime = RuntimeInfo::default();
    FillOneImportJobInfo(&mut rows, &job, Some(&runtime));
    assert_eq!(rows[1][8], ShowValue::Uint64(0));
    assert_eq!(rows[1][11], ShowValue::Null);
    assert_eq!(rows[1][12], ShowValue::Null);
    assert_eq!(rows[1][14], ShowValue::String("10.000000000".into()));

    job.status = "finished".into();
    job.imported_rows = 123;
    job.start_time = job.update_time;
    job.end_time = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(20));
    FillOneImportJobInfo(&mut rows, &job, None);
    assert_eq!(rows[2][8], ShowValue::Uint64(123));
    assert_ne!(rows[2][11], ShowValue::Null);
    assert_ne!(rows[2][12], ShowValue::Null);
    runtime.Step = proto::ImportStepImport;
    runtime.Processed = 10;
    runtime.Total = 100_000;
    runtime.Speed = 2;
    FillOneImportJobInfo(&mut rows, &job, Some(&runtime));
    for (col, value) in [(16, "10B"), (17, "97.66KiB"), (18, "0"), (20, "13:53:15")] {
        assert_eq!(rows[3][col], ShowValue::String(value.into()));
    }
    runtime.UpdateTime = Some(astersql_types::time::NewTime(
        astersql_types::time::FromDate(1970, 1, 1, 0, 0, 30, 0),
        astersql_parser_mysql::r#type::TypeDatetime,
        0,
    ));
    FillOneImportJobInfo(&mut rows, &job, Some(&runtime));
    assert_eq!(rows[4][14], ShowValue::String("30.000000000".into()));
    runtime.Step = proto::ImportStepCollectConflicts;
    runtime.Processed = 12;
    runtime.Total = 34;
    runtime.Speed = 5;
    FillOneImportJobInfo(&mut rows, &job, Some(&runtime));
    for (col, value) in [
        (16, "12 conflicts"),
        (17, "34 conflicts"),
        (19, "5 conflicts/s"),
    ] {
        assert_eq!(rows[5][col], ShowValue::String(value.into()));
    }
    job.step = "preparing".into();
    runtime.Step = proto::StepInit;
    FillOneImportJobInfo(&mut rows, &job, Some(&runtime));
    assert_eq!(rows[6][5], ShowValue::String("preparing".into()));
    assert_eq!(rows[6][15], ShowValue::String("init".into()));
    for (status, step, size, expected) in [
        ("pending", "", 0, "N/A"),
        ("running", "preparing", 0, "N/A"),
        ("running", "importing", 0, "0B"),
        ("running", "preparing", 3, "3B"),
    ] {
        job.status = status.into();
        job.step = step.into();
        job.source_file_size = Some(size);
        FillOneImportJobInfo(&mut rows, &job, None);
        assert_eq!(rows.last().unwrap()[7], ShowValue::String(expected.into()));
    }
}

#[test]
fn test_fetch_show_session_states_commit_573231a() {
    use crate::show::session_token_json;
    use astersql_sessionctx_sessionstates as sessionstates;
    sessionstates::ResetSigningCertForTest();
    assert!(session_token_json(None).unwrap().is_none());
    assert!(
        session_token_json(Some(("matched", "%")))
            .unwrap()
            .is_none()
    );

    use astersql_util::misc::{CreateCertificates, PublicKeyAlgorithm, SignatureAlgorithm};
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    CreateCertificates(
        &cert,
        &key,
        2048,
        PublicKeyAlgorithm::Rsa,
        SignatureAlgorithm::Unspecified,
    )
    .unwrap();
    sessionstates::SetKeyPath(key.to_string_lossy().into_owned());
    sessionstates::SetCertPath(cert.to_string_lossy().into_owned());

    let json = session_token_json(Some(("matched", "%"))).unwrap().unwrap();
    sessionstates::ValidateSessionToken(json.as_bytes(), "matched", "%").unwrap();
    assert!(sessionstates::ValidateSessionToken(json.as_bytes(), "matched", "192.0.2.1").is_err());
    sessionstates::ResetSigningCertForTest();
}
