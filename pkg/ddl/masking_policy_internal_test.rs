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

use crate::job_worker::JobExecutionContext;
use crate::persistent_masking_actions::*;
use crate::persistent_modify_column::sync_policy;
use astersql_kv::Transaction;
use astersql_meta_model::{ColumnInfo, TableInfo, group_3::MaskingPolicyInfo};

#[derive(Default)]
struct PolicyContext {
    marks: usize,
    missing: bool,
    write: Option<String>,
}

impl JobExecutionContext for PolicyContext {
    fn with_transaction(
        &mut self,
        _: &mut dyn FnMut(&mut dyn Transaction) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<u8>, String> {
        unreachable!()
    }

    fn mark_must_rollback_transaction_on_error(&mut self) {
        self.marks += 1;
    }

    fn must_rollback_transaction_on_error(&self) -> bool {
        self.marks > 0
    }

    fn masking_policy_timestamp(&mut self) -> Result<String, String> {
        Ok("2026-12-01 12:00:00".into())
    }

    fn query(&mut self, _: &str, label: &str) -> Result<Vec<Vec<String>>, String> {
        if label == "query-masking-policy" {
            if self.missing {
                return Err("Table 'mysql.tidb_masking_policy' doesn't exist".into());
            }
            let mut row = vec![String::new(); 14];
            for index in [0, 4, 6] {
                row[index] = "1".into();
            }
            row[2] = "old_db".into();
            row[3] = "old_table".into();
            row[5] = "secret".into();
            row[7] = "MASK_FULL(secret)".into();
            row[8] = "ENABLED".into();
            row[11] = self.masking_policy_timestamp()?;
            row[12] = self.masking_policy_timestamp()?;
            return Ok(vec![row]);
        }
        assert_eq!(
            self.marks,
            if label == "update-masking-policy-table-id" {
                2
            } else {
                1
            },
            "rollback marks before {label}"
        );
        self.write = Some(label.into());
        Err("write failed".into())
    }
}

#[test]
#[allow(non_snake_case)]
fn TestMaskingPolicyOperationsRequireSysTable() {
    let mut ctx = PolicyContext {
        missing: true,
        ..Default::default()
    };
    let table = TableInfo {
        ID: 1,
        ..Default::default()
    };
    let column = ColumnInfo::default();
    for result in [
        drop_policies_on_table(&mut ctx, 1),
        drop_policies_on_column(&mut ctx, 1, 1),
        sync_policy(&mut ctx, &table, &column, &column),
        update_policy_names(&mut ctx, 1, "new_db", "new_table"),
        update_policy_table_id(&mut ctx, 1, 2),
    ] {
        assert_eq!(
            result.unwrap_err(),
            "[schema:1146]Table 'mysql.tidb_masking_policy' doesn't exist"
        );
    }
    assert_eq!(ctx.marks, 1);
    assert!(ctx.write.is_none());
}

#[test]
#[allow(non_snake_case)]
fn TestMaskingPolicyMutatingHelpersSetMustRollbackTxnOnError() {
    fn invoke(label: &str, run: impl FnOnce(&mut PolicyContext) -> Result<(), String>) {
        let mut ctx = PolicyContext::default();
        assert_eq!(run(&mut ctx).unwrap_err(), "write failed");
        assert_eq!(ctx.write.as_deref(), Some(label));
        assert!(ctx.must_rollback_transaction_on_error());
    }

    invoke("create-masking-policy", |ctx| {
        insert_policy(ctx, &mut MaskingPolicyInfo::default())
    });
    invoke("update-masking-policy", |ctx| {
        let table = TableInfo {
            ID: 1,
            ..Default::default()
        };
        let mut column = ColumnInfo::default();
        column.ID = 1;
        column.Name = astersql_meta_model::ast::NewCIStr("secret");
        column.SetType(3);
        sync_policy(ctx, &table, &column, &column)
    });
    invoke("drop-masking-policy", |ctx| drop_policies_on_table(ctx, 1));
    invoke("drop-masking-policy", |ctx| {
        drop_policies_on_column(ctx, 1, 1)
    });
    invoke("drop-masking-policies-by-db", |ctx| {
        drop_policies_by_database(ctx, "db")
    });
    invoke("update-masking-policy-names", |ctx| {
        update_policy_names(ctx, 1, "new_db", "new_table")
    });
    invoke("update-masking-policy-table-id", |ctx| {
        update_policy_table_id(ctx, 1, 2)
    });

    invoke("update-masking-policy-names", |ctx| {
        update_policy_names(ctx, 1, "OLD_DB", "OLD_TABLE")
    });
    let mut ctx = PolicyContext::default();
    update_policy_names(&mut ctx, 1, "old_db", "old_table").unwrap();
    assert_eq!(ctx.marks, 0);
}

#[test]
fn alter_merges_only_submitted_attribute_after_rename() {
    use astersql_meta_model::group_3::*;
    let original = MaskingPolicyInfo {
        ColumnName: ast::NewCIStr("new_name"),
        Expression: "MASK_FULL(new_name)".into(),
        MaskingType: "MASK_FULL".into(),
        RestrictOps: 8,
        Status: MaskingPolicyStatusEnabled,
        ..Default::default()
    };
    let submitted = MaskingPolicyInfo {
        ColumnName: ast::NewCIStr("old_name"),
        Expression: "MASK_NULL(old_name)".into(),
        MaskingType: "MASK_NULL".into(),
        RestrictOps: 1,
        Status: MaskingPolicyStatusDisabled,
        ..Default::default()
    };
    for action in [61, 62, 64, 65, 0] {
        let mut p = original.clone();
        merge_alter(&mut p, &submitted, action).unwrap();
        assert_eq!(p.RestrictOps, if matches!(action, 0 | 65) { 1 } else { 8 });
        assert_eq!(
            p.Status == MaskingPolicyStatusDisabled,
            matches!(action, 0 | 61 | 62)
        );
        assert_eq!(p.MaskingType == "MASK_NULL", matches!(action, 0 | 64));
        assert!(p.Expression.contains("new_name"));
    }
    let mut bad = submitted;
    bad.Expression = "MASK_NULL(other)".into();
    assert!(
        merge_alter(&mut original.clone(), &bad, 64)
            .unwrap_err()
            .contains("8275")
    );
}

#[test]
fn masking_target_reschedules_without_mutating_submitted_args() {
    use astersql_meta_model::group_3::*;
    let mut job = Job {
        schema_name: "old".into(),
        table_name: "t".into(),
        raw_args: b"original".to_vec(),
        ..Default::default()
    };
    let p = MaskingPolicyInfo {
        DBName: ast::NewCIStr("New"),
        TableName: ast::NewCIStr("T"),
        ..Default::default()
    };
    assert!(reschedule(&mut job, &p));
    assert_eq!(job.involving_schema_info[0].database, "new");
    assert_eq!(job.raw_args, b"original");
    assert!(!reschedule(&mut job, &p));
}

#[test]
fn rebound_policy_history_preserves_statement_form_and_literals() {
    use astersql_meta_model::ast::NewCIStr;
    let p = MaskingPolicyInfo {
        Name: NewCIStr("p"),
        DBName: NewCIStr("next"),
        TableName: NewCIStr("t`2"),
        ColumnName: NewCIStr("new"),
        Expression: "CONCAT(`new`, 'old')".into(),
        ..Default::default()
    };
    let sql = rebound_query(
        "ALTER TABLE t ADD MASKING POLICY p ON (old) AS concat(old,'old') DISABLE",
        &p,
    )
    .unwrap();
    assert_eq!(
        sql,
        "ALTER TABLE `next`.`t``2` ADD MASKING POLICY `p` ON (`new`) AS CONCAT(`new`, 'old') DISABLE"
    );
    assert!(rebound_query("DROP TABLE t", &p).is_none());
}

#[test]
fn recovered_policy_insert_rebinds_names_and_requires_the_original_column_id() {
    use astersql_meta_model::ast::NewCIStr;
    let row = [
        "11",
        "p",
        "old",
        "t",
        "7",
        "secret",
        "8",
        "MASK_FULL(old.t.secret)",
        "ENABLED",
        "MASK_FULL",
        "CTAS",
        "2026-01-01 00:00:00",
        "2026-01-01 00:00:00",
        "root",
    ]
    .map(str::to_owned);
    let mut table = TableInfo {
        ID: 7,
        Name: NewCIStr("restored"),
        ..Default::default()
    };
    assert!(
        recovered_policy_insert(&row, "dest", &table)
            .unwrap_err()
            .contains("1054")
    );
    table.Columns.push(ColumnInfo {
        ID: 8,
        Name: NewCIStr("renamed"),
        ..Default::default()
    });
    let sql = recovered_policy_insert(&row, "dest", &table).unwrap();
    assert!(sql.contains("restored") && sql.contains("dest") && sql.contains("renamed"));
    assert!(!sql.contains("old.t.secret"));
}
