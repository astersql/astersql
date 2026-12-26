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
        update_policy_table_id_after_truncate(&mut ctx, 1, 2, &mut Default::default()),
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
        update_policy_table_id_after_truncate(ctx, 1, 2, &mut Default::default())
    });

    let mut ctx = PolicyContext::default();
    update_policy_names(&mut ctx, 1, "OLD_DB", "OLD_TABLE").unwrap();
    assert_eq!(ctx.marks, 0);
}
