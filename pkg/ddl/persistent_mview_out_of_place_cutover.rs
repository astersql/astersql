// Copyright 2026 AsterSQL.
// Copyright 2024 PingCAP, Inc.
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

//! Atomic promotion of a materialized-view shadow table.

use crate::job_worker::JobExecutionContext;
use astersql_meta::TransactionMutator;
use astersql_meta_model::{
    SchemaState, TableInfo,
    group_3::{Job, JobState},
};
use std::collections::HashSet;
use std::sync::Arc;

fn cancel(job: &mut Job, message: impl ToString) -> String {
    job.state = JobState::Cancelled;
    message.to_string()
}

fn invalid(job: &mut Job, detail: &str) -> String {
    cancel(
        job,
        format!("[ddl:8204]refresh materialized view complete OUT OF PLACE cutover: {detail}"),
    )
}

pub(crate) fn validate_cutover_args(
    job: &mut Job,
    old_mview_id: i64,
    shadow_table_id: i64,
    build_read_tso: u64,
) -> Result<(), String> {
    if old_mview_id != job.table_id {
        return Err(invalid(job, "mismatched old materialized view id"));
    }
    if old_mview_id == shadow_table_id {
        return Err(invalid(
            job,
            "shadow table id equals old materialized view id",
        ));
    }
    if build_read_tso == 0 {
        return Err(invalid(job, "invalid build read tso"));
    }
    Ok(())
}

pub(crate) fn validate_old_materialized_view(
    job: &mut Job,
    old: &TableInfo,
    expected_revision: Option<u64>,
) -> Result<Vec<i64>, String> {
    let mview = old
        .MaterializedView
        .as_ref()
        .ok_or_else(|| invalid(job, "old object is not a materialized view"))?;
    if mview.BaseTableIDs.len() != 1 {
        return Err(invalid(
            job,
            &format!(
                "materialized view must reference exactly one base table in Stage-1, got {}",
                mview.BaseTableIDs.len()
            ),
        ));
    }
    if let Some(expected) = expected_revision
        && expected != old.Revision
    {
        return Err(invalid(
            job,
            &format!(
                "stale old materialized view revision detected before cutover, expected {expected} but got {}",
                old.Revision
            ),
        ));
    }
    Ok(mview.BaseTableIDs.clone())
}

pub(crate) fn validate_shadow_table(
    job: &mut Job,
    shadow: &TableInfo,
    old_mview_id: i64,
) -> Result<(), String> {
    if shadow.MaterializedView.is_some()
        || shadow.MaterializedViewLog.is_some()
        || shadow.View.is_some()
        || shadow.Sequence.is_some()
    {
        return Err(invalid(
            job,
            "shadow table is not a protected physical table",
        ));
    }
    let metadata = shadow
        .MaterializedViewShadow
        .as_ref()
        .ok_or_else(|| invalid(job, "shadow table is missing shadow metadata"))?;
    if metadata.SourceMViewID != old_mview_id {
        return Err(invalid(
            job,
            "shadow table source materialized view id mismatch",
        ));
    }
    if shadow.State != SchemaState::Public {
        return Err(invalid(
            job,
            &format!("shadow table is not in public, but {}", shadow.State),
        ));
    }
    Ok(())
}

pub(crate) fn replace_materialized_view_id(
    ids: &[i64],
    old_id: i64,
    new_id: i64,
) -> (Vec<i64>, bool) {
    let mut replaced = false;
    let mut seen = HashSet::new();
    let result = ids
        .iter()
        .copied()
        .filter_map(|mut id| {
            if id == old_id {
                id = new_id;
                replaced = true;
            }
            seen.insert(id).then_some(id)
        })
        .collect();
    (result, replaced)
}

pub(crate) fn rewrite_materialized_view_base(
    table: &mut TableInfo,
    old_id: i64,
    new_id: i64,
) -> Result<(), String> {
    let base = table
        .MaterializedViewBase
        .as_mut()
        .ok_or("base table materialized view metadata missing")?;
    let (ids, replaced) = replace_materialized_view_id(&base.MViewIDs, old_id, new_id);
    if !replaced {
        return Err("old materialized view id is missing in base table metadata".into());
    }
    base.MViewIDs = ids;
    Ok(())
}

pub fn step(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<i64, String> {
    use astersql_meta_model::group_2::JobArgsCompat;
    let mut args =
        astersql_meta_model::group_2::GetRefreshMaterializedViewCompleteOutOfPlaceCutoverArgs(job)
            .map_err(|e| cancel(job, e))?;
    validate_cutover_args(job, args.OldMViewID, args.ShadowTableID, args.BuildReadTSO)?;

    astersql_testkit_testfailpoint::inject_value(
        "github.com/pingcap/tidb/pkg/ddl/mViewOutOfPlaceAllocatedMLog",
        &args.NewMLogID.to_string(),
    );
    let mut old = None;
    let mut promoted = None;
    let mut affected = Vec::new();
    context.with_transaction(&mut |txn| {
        let meta = TransactionMutator::new(txn);
        old = meta.get_table(job.schema_id, args.OldMViewID)?;
        promoted = meta.get_table(job.schema_id, args.ShadowTableID)?;
        Ok(Vec::new())
    })?;
    let old = old.ok_or_else(|| invalid(job, "old materialized view does not exist"))?;
    let mut promoted = promoted.ok_or_else(|| invalid(job, "shadow table does not exist"))?;
    let base_ids = validate_old_materialized_view(job, &old, args.ExpectedOldMViewRevision)?;
    // Legacy ordinary-index DDL can leave Revision unchanged. The shadow is
    // the pre-build index snapshot; compare it inside the worker transaction
    // so concurrent MV index DDL is still subject to the cutover CAS.
    if args.ExpectedOldMViewRevision.is_some()
        && serde_json::to_value(&old.Indices).map_err(|e| cancel(job, e))?
            != serde_json::to_value(&promoted.Indices).map_err(|e| cancel(job, e))?
    {
        return Err(invalid(
            job,
            "stale old materialized view revision detected before cutover",
        ));
    }
    validate_shadow_table(job, &promoted, args.OldMViewID)?;

    if args.OldMLogID != 0 && !context.lock_mlog_for_cutover(args.OldMLogID)? {
        let detail = format!(
            "refresh materialized view complete OUT OF PLACE cutover for {}.{}: timed out waiting for materialized view log purge; retry refresh",
            job.schema_name, job.table_name
        );
        let error = astersql_util_dbterror_exeerrors::exeerrors::ErrMVAdvisoryLockConflict
            .FastGenByArgs(&[detail.into()]);
        return Err(cancel(job, error));
    }
    let mut updates = Vec::new();
    let mut old_log = None;
    let mut new_log = None;
    context.with_transaction(&mut |txn| {
        let meta = TransactionMutator::new(txn);
        let schema = job.schema_id;
        let load = |job: &mut Job, id| {
            meta.get_table(schema, id)?
                .ok_or_else(|| invalid(job, &format!("table {id} not found")))
        };
        for &id in &base_ids {
            let mut base = load(job, id)?;
            rewrite_materialized_view_base(&mut base, old.ID, promoted.ID)
                .map_err(|e| invalid(job, &e))?;
            let log_id = base.MaterializedViewBase.as_ref().unwrap().MLogID;
            updates.push(base);
            if log_id != 0 {
                let mut log = load(job, log_id)?;
                let info = log
                    .MaterializedViewLog
                    .as_mut()
                    .filter(|l| l.BaseTableID == id)
                    .ok_or_else(|| invalid(job, "materialized view log metadata is invalid"))?;
                let (ids, replaced) =
                    replace_materialized_view_id(&info.DependentMViewIDs, old.ID, promoted.ID);
                if replaced {
                    info.DependentMViewIDs = ids;
                    updates.push(log);
                }
            }
        }
        let output = old.MaterializedViewBase.as_ref();
        if output.map_or(0, |b| b.MLogID) != args.OldMLogID {
            return Err(invalid(job, "output log changed; retry refresh"));
        }
        if args.OldMLogID != 0 {
            let log = load(job, args.OldMLogID)?;
            if args.NewMLogID <= 0 || args.NewMLogID == args.OldMLogID {
                return Err(invalid(job, "invalid replacement log id"));
            }
            let mut replacement = log.clone();
            replacement.ID = args.NewMLogID;
            replacement.Revision = 0;
            replacement
                .MaterializedViewLog
                .as_mut()
                .filter(|l| l.BaseTableID == old.ID)
                .ok_or_else(|| invalid(job, "materialized view log metadata is invalid"))?
                .BaseTableID = promoted.ID;
            if let Some(replica) = &mut replacement.TiFlashReplica {
                replica.Available = false;
                replica.AvailablePartitionIDs.clear();
            }
            old_log = Some(Box::new(log));
            new_log = Some(Box::new(replacement));
        }
        if let Some(output) = output {
            for &id in &output.MViewIDs {
                let mut child = load(job, id)?;
                let view = child
                    .MaterializedView
                    .as_mut()
                    .ok_or_else(|| invalid(job, "dependent materialized view metadata missing"))?;
                view.BaseTableIDs =
                    replace_materialized_view_id(&view.BaseTableIDs, old.ID, promoted.ID).0;
                updates.push(child);
            }
        }
        Ok(Vec::new())
    })?;

    context.mark_must_rollback_transaction_on_error();
    context
        .migrate_mview_refresh_info(&args)
        .map_err(|e| cancel(job, e))?;
    cutover_fault(
        job,
        "mockMViewRefreshOutOfPlaceCutoverAfterMigrateRefreshInfoError",
    )?;
    promoted.MaterializedViewBase = old.MaterializedViewBase.clone();
    if let Some(log) = &mut new_log {
        astersql_testkit_testfailpoint::inject_value(
            "github.com/pingcap/tidb/pkg/ddl/mViewOutOfPlaceBeforeRetireMLog",
            &args.OldMLogID.to_string(),
        );
        context.query(
            &format!(
                "DELETE FROM mysql.tidb_mlog_purge_info WHERE MLOG_ID={}",
                args.OldMLogID
            ),
            "mlog-purge-info-retire",
        )?;
        crate::persistent_create_materialized_view_log::upsert_purge_info(context, job, log)?;
        context.with_transaction(&mut |txn| {
            TransactionMutator::new(txn).drop_table_and_auto_ids(job.schema_id, args.OldMLogID)?;
            Ok(Vec::new())
        })?;
        crate::persistent_create_table::create_table(context, job, log, false)?;
        promoted.MaterializedViewBase.as_mut().unwrap().MLogID = log.ID;
    }
    promoted.Name = old.Name.clone();
    promoted.Comment = old.Comment.clone();
    promoted.MaterializedView = old.MaterializedView.clone();
    promoted.MaterializedViewShadow = None;
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        let mut meta = TransactionMutator::new(txn);
        meta.drop_table_and_auto_ids(job.schema_id, args.OldMViewID)?;
        meta.update_table(job.schema_id, &mut promoted)?;
        for table in &mut updates {
            table.UpdateTS = meta.start_ts();
            meta.update_table(job.schema_id, table)?;
            affected.push(table.ID);
        }
        version = meta.gen_schema_version()?;
        meta.set_mview_cutover_schema_diff(
            job,
            version,
            args.OldMViewID,
            args.ShadowTableID,
            (args.OldMLogID, args.NewMLogID),
            &affected,
        )?;
        Ok(Vec::new())
    })?;
    cutover_fault(job, "mockMViewRefreshOutOfPlaceCutoverAfterMetadataError")?;
    cutover_fault(job, "asyncNotifyEventError")?;
    args.OldMViewHasAffinity = old.Affinity.is_some();
    crate::persistent_actions::async_notify_event(
        context,
        job,
        -1,
        astersql_ddl_notifier::NewMViewRefreshOutOfPlaceCutoverEvent(
            Some(Box::new(promoted.clone())),
            Some(Box::new(old)),
            new_log,
            old_log,
        ),
    )?;
    cutover_fault(job, "mockMViewRefreshOutOfPlaceCutoverBeforeCommitError")?;
    job.FillArgs(args);
    job.encode(true).map_err(|e| e.to_string())?;
    job.finish_table_job(
        JobState::Done,
        SchemaState::Public,
        version,
        Arc::new(promoted),
    );
    Ok(version)
}

// These Go fault points exercise the worker's existing transaction rollback,
// including refresh-info migration and notifier publication in that transaction.
fn cutover_fault(job: &mut Job, point: &str) -> Result<(), String> {
    if let Some(message) = astersql_testkit_testfailpoint::eval_string(&format!(
        "github.com/pingcap/tidb/pkg/ddl/{point}"
    )) {
        if message == "retry" {
            return Err(format!("retry materialized view cutover at {point}"));
        }
        return Err(cancel(job, message));
    }
    Ok(())
}
