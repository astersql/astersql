// Copyright 2026 AsterSQL.

//! Limited persistent ADD INDEX adapter for the existing distributed backfill.
use crate::job_worker::JobExecutionContext;
use astersql_meta_model::group_2::JobArgsCompat;
use astersql_meta_model::group_3::{ACTION_ADD_INDEX, Job, JobState};
use astersql_meta_model::{IndexInfo, SchemaState, TableInfo};
use astersql_util_dbterror::ErrCancelledDDLJob;

pub(crate) fn is_queued_cancellation(job: &Job) -> bool {
    job.tp == ACTION_ADD_INDEX
        && matches!(job.state, JobState::Cancelling | JobState::Rollingback)
        && job.schema_state == SchemaState::None
}

pub(crate) fn has_prepared_index(job: &Job) -> bool {
    job.tp == ACTION_ADD_INDEX
        && serde_json::from_slice::<serde_json::Value>(&job.raw_args)
            .ok()
            .is_some_and(|args| args.get("prepared_index").is_some())
}

fn is_cancelling_before_reorg(job: &Job) -> bool {
    job.state == JobState::Cancelling
        && job.snapshot_ver == 0
        && matches!(
            job.schema_state,
            SchemaState::DeleteOnly | SchemaState::WriteOnly
        )
}

pub(crate) fn can_convert_cancellation(job: &Job) -> bool {
    is_cancelling_before_reorg(job) && has_prepared_index(job)
}

fn write(
    context: &mut dyn JobExecutionContext,
    job: &Job,
    table: &mut TableInfo,
) -> Result<i64, String> {
    let mut version = 0;
    context.with_transaction(&mut |txn| {
        let mut meta = astersql_meta::TransactionMutator::new(txn);
        version = meta.gen_schema_version()?;
        meta.set_table_schema_diff(job, version)?;
        meta.update_table(job.schema_id, table)?;
        Ok(Vec::new())
    })?;
    Ok(version)
}

pub fn step(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<i64, String> {
    if is_queued_cancellation(job) {
        // A queued job has not published metadata. A same-named index can
        // belong to an earlier job, even when it has the predicted ID.
        job.state = JobState::Cancelled;
        return Err(ErrCancelledDDLJob.to_string());
    }
    let mut args: serde_json::Value =
        serde_json::from_slice(&job.raw_args).map_err(|e| e.to_string())?;
    let converting = is_cancelling_before_reorg(job);
    let mut prepared: IndexInfo =
        serde_json::from_value(args["prepared_index"].clone()).map_err(|error| {
            if converting {
                job.state = JobState::Cancelled;
            }
            error.to_string()
        })?;
    let mut table = None;
    context.with_transaction(&mut |txn| {
        table =
            astersql_meta::TransactionMutator::new(txn).get_table(job.schema_id, job.table_id)?;
        Ok(Vec::new())
    })?;
    let mut table = table.ok_or_else(|| {
        if converting {
            job.state = JobState::Cancelled;
        }
        "ADD INDEX table missing"
    })?;
    if matches!(job.state, JobState::Cancelling | JobState::Rollingback) {
        let position = table.Indices.iter().position(|index| {
            index.ID == prepared.ID
                && index.Name.L == prepared.Name.L
                && index.State != SchemaState::Public
        });
        if converting {
            let Some(position) = position else {
                job.state = JobState::Cancelled;
                return Err(ErrCancelledDDLJob.to_string());
            };
            let index = &mut table.Indices[position];
            let version = if index.State == SchemaState::DeleteOnly {
                0
            } else {
                index.State = SchemaState::DeleteOnly;
                write(context, job, &mut table)?
            };
            job.schema_state = SchemaState::DeleteOnly;
            job.state = JobState::Rollingback;
            // Return the version so the worker commits the conversion while
            // retaining the cancellation error on the durable job.
            job.error = Some(ErrCancelledDDLJob.to_string());
            job.error_count += 1;
            return Ok(version);
        }
        let removed = position.map(|position| table.Indices[position].clone());
        let version = if let Some(index) = &removed {
            table.Indices.retain(|candidate| candidate.ID != index.ID);
            write(context, job, &mut table)?
        } else {
            0
        };
        let args = astersql_meta_model::group_2::ModifyIndexArgs {
            IndexArgs: removed
                .into_iter()
                .map(|index| astersql_meta_model::group_2::IndexArg {
                    IndexID: index.ID,
                    ..Default::default()
                })
                .collect(),
            PartitionIDs: table
                .GetPartitionInfo()
                .map(|p| p.Definitions.iter().map(|p| p.ID).collect())
                .unwrap_or_default(),
            ..Default::default()
        };
        job.FillFinishedArgs(args);
        // The worker reloads the job before registering delete ranges.
        job.encode(true).map_err(|e| e.to_string())?;
        job.finish_table_job(
            JobState::RollbackDone,
            SchemaState::None,
            version,
            std::sync::Arc::new(table),
        );
        return Ok(version);
    }
    if job.schema_state == SchemaState::None {
        if table
            .Indices
            .iter()
            .any(|index| index.Name.L == prepared.Name.L)
        {
            job.state = JobState::Cancelled;
            return Err(format!("duplicate index {}", prepared.Name.O));
        }
        table.MaxIndexID = table
            .MaxIndexID
            .checked_add(1)
            .ok_or("index ID exhausted")?;
        prepared.ID = table.MaxIndexID;
        prepared.State = SchemaState::DeleteOnly;
        prepared.Table = table.Name.clone();
        crate::persistent_actions::initialize_reorg_indexes(
            context,
            job,
            std::slice::from_mut(&mut prepared),
        )?;
        // Persist the ID actually allocated under the DDL transaction. The
        // owner may resume or cancel this job after its in-memory state is lost.
        args["prepared_index"] = serde_json::to_value(&prepared).map_err(|e| e.to_string())?;
        if let Some(first) = args
            .get_mut("index_args")
            .and_then(|args| args.as_array_mut())
            .and_then(|args| args.first_mut())
        {
            first["index_id"] = serde_json::json!(prepared.ID);
        }
        job.raw_args = serde_json::to_vec(&args).map_err(|e| e.to_string())?;
        table.Indices.push(prepared);
        job.schema_state = SchemaState::DeleteOnly;
        return write(context, job, &mut table);
    }
    let position = table
        .Indices
        .iter()
        .position(|index| index.Name.L == prepared.Name.L && index.ID == prepared.ID)
        .ok_or("ADD INDEX prepared metadata missing")?;
    match job.schema_state {
        SchemaState::DeleteOnly => {
            table.Indices[position].State = SchemaState::WriteOnly;
            job.schema_state = SchemaState::WriteOnly;
        }
        SchemaState::WriteOnly => {
            table.Indices[position].State = SchemaState::WriteReorganization;
            job.schema_state = SchemaState::WriteReorganization;
            context.with_transaction(&mut |txn| {
                job.snapshot_ver = txn.StartTS();
                Ok(Vec::new())
            })?;
        }
        SchemaState::WriteReorganization => {
            let meta = job
                .reorg_meta
                .as_ref()
                .ok_or("ADD INDEX reorg metadata missing")?;
            if !meta.IsDistReorg || !meta.UseCloudStorage {
                return Err("limited ADD INDEX adapter requires distributed global sort".into());
            }
            let start = astersql_tablecodec::GenTableRecordPrefix(table.ID).0;
            let end = astersql_kv::Key(start.clone()).PrefixNext().0;
            let request = crate::backfilling::IndexBackfillBatch {
                schema_id: job.schema_id,
                table_id: table.ID,
                index_ids: vec![table.Indices[position].ID],
                task: crate::backfilling::ReorgBackfillTask {
                    physical_table_id: table.ID,
                    start_key: start,
                    end_key: end,
                    ..Default::default()
                },
                batch_size: meta.GetBatchSize().max(1) as usize,
                resource_group: meta.ResourceGroupName.clone(),
                sql_mode: job.sql_mode as i64,
            };
            match table.Indices[position].BackfillState {
                astersql_meta_model::BackfillStateReadyToMerge => {
                    table.Indices[position].BackfillState =
                        astersql_meta_model::BackfillStateMerging;
                    return write(context, job, &mut table);
                }
                astersql_meta_model::BackfillStateMerging => {
                    let rows = job.get_row_count();
                    context.merge_modified_indexes(request, job)?;
                    job.set_row_count(rows);
                }
                _ => {
                    context.ingest_modified_indexes(request, job)?;
                    table.Indices[position].BackfillState =
                        astersql_meta_model::BackfillStateReadyToMerge;
                    return write(context, job, &mut table);
                }
            }
            table.Indices[position].BackfillState = astersql_meta_model::BackfillStateInapplicable;
            table.Indices[position].State = SchemaState::Public;
            job.schema_state = SchemaState::Public;
            let version = write(context, job, &mut table)?;
            let finished = astersql_meta_model::group_2::ModifyIndexArgs {
                IndexArgs: vec![astersql_meta_model::group_2::IndexArg {
                    IndexID: table.Indices[position].ID,
                    ..Default::default()
                }],
                PartitionIDs: table
                    .GetPartitionInfo()
                    .map(|p| p.Definitions.iter().map(|p| p.ID).collect())
                    .unwrap_or_default(),
                ..Default::default()
            };
            job.finish_table_job(
                JobState::Done,
                SchemaState::Public,
                version,
                std::sync::Arc::new(table),
            );
            job.FillFinishedArgs(finished);
            return Ok(version);
        }
        _ => return Err("unexpected ADD INDEX schema state".into()),
    }
    write(context, job, &mut table)
}
