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

use crate::proto::{ChunkWire, ServerInfo};
use astersql_errors as errors;
use astersql_executor_importer as importer;
use astersql_meta_model as model;
use astersql_parser_ast as ast;
use std::collections::HashMap;
use std::sync::Arc;

// TaskMeta 对应 Go 的 IMPORT INTO 顶层任务元数据；所有字段在 Go 中都要求可序列化。
#[derive(Clone, Default)]
pub struct TaskMeta {
    // IMPORT INTO job id，对应 mysql.tidb_import_jobs。
    pub JobID: i64,
    pub Plan: importer::Plan,
    pub Stmt: String,
    // Summary 汇总整个导入任务的进度和结果。
    pub Summary: importer::Summary,
    // EligibleInstances 为空时表示所有实例都可执行；非分布式导入时用于绑定发起实例。
    pub EligibleInstances: Vec<ServerInfo>,
    // ChunkMap 以 engine ID 为键保存待导入文件块，CSV split_file 会预先拆到不同 engine。
    pub ChunkMap: std::collections::HashMap<i32, Vec<importer::Chunk>>,
    // PreparedMetaExternalPath 指向 prepare 阶段写入外部存储的 chunk 元数据。
    pub PreparedMetaExternalPath: String,
}

/// 步骤摘要线格式（字节数与行数）。
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct StepSummaryWire {
    #[serde(alias = "input-bytes")]
    bytes: i64,
    #[serde(alias = "input-rows")]
    rows: i64,
}

impl From<&importer::StepSummary> for StepSummaryWire {
    fn from(summary: &importer::StepSummary) -> Self {
        Self {
            bytes: summary.Bytes,
            rows: summary.RowCnt,
        }
    }
}

impl From<StepSummaryWire> for importer::StepSummary {
    fn from(summary: StepSummaryWire) -> Self {
        Self {
            Bytes: summary.bytes,
            RowCnt: summary.rows,
        }
    }
}

/// 整任务 Summary 的线格式，覆盖 encode/merge/ingest/冲突各阶段摘要。
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct SummaryWire {
    #[serde(alias = "encode-summary")]
    encode: StepSummaryWire,
    #[serde(alias = "merge-summary")]
    merge: StepSummaryWire,
    #[serde(alias = "ingest-summary")]
    ingest: StepSummaryWire,
    #[serde(alias = "collect-conflicts-summary")]
    collect_conflicts: StepSummaryWire,
    #[serde(alias = "resolve-conflicts-summary")]
    resolve_conflicts: StepSummaryWire,
    #[serde(alias = "row-count")]
    imported_rows: i64,
    #[serde(alias = "conflict-row-count")]
    conflict_rows: u64,
    #[serde(alias = "too-many-conflicts")]
    too_many_conflicts: bool,
}

impl From<&importer::Summary> for SummaryWire {
    fn from(summary: &importer::Summary) -> Self {
        Self {
            encode: (&summary.EncodeSummary).into(),
            merge: (&summary.MergeSummary).into(),
            ingest: (&summary.IngestSummary).into(),
            collect_conflicts: (&summary.CollectConflictsSummary).into(),
            resolve_conflicts: (&summary.ResolveConflictsSummary).into(),
            imported_rows: summary.ImportedRows,
            conflict_rows: summary.ConflictRowCnt,
            too_many_conflicts: summary.TooManyConflicts,
        }
    }
}

impl From<SummaryWire> for importer::Summary {
    fn from(summary: SummaryWire) -> Self {
        Self {
            EncodeSummary: summary.encode.into(),
            MergeSummary: summary.merge.into(),
            IngestSummary: summary.ingest.into(),
            CollectConflictsSummary: summary.collect_conflicts.into(),
            ResolveConflictsSummary: summary.resolve_conflicts.into(),
            ImportedRows: summary.imported_rows,
            ConflictRowCnt: summary.conflict_rows,
            TooManyConflicts: summary.too_many_conflicts,
        }
    }
}

/// importer::Plan 的可序列化子集，用于 TaskMeta wire。
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct PlanWire {
    #[serde(default, alias = "QuerySource")]
    query_source: Option<importer::QuerySource>,
    #[serde(rename = "DBName", alias = "db_name")]
    db_name: String,
    #[serde(rename = "DBID", alias = "db_id")]
    db_id: i64,
    #[serde(default, alias = "TableInfo")]
    table_info: Option<model::TableInfo>,
    #[serde(default, alias = "DesiredTableInfo")]
    desired_table_info: Option<model::TableInfo>,
    table_id: Option<i64>,
    table_name: Option<String>,
    #[serde(alias = "Path")]
    path: String,
    #[serde(alias = "Format")]
    format: String,
    #[serde(alias = "Restrictive")]
    restrictive: bool,
    #[serde(alias = "LocationID")]
    location_id: String,
    #[serde(alias = "SQLMode")]
    sql_mode: i64,
    #[serde(alias = "ImportantSysVars")]
    important_sys_vars: HashMap<String, String>,
    #[serde(alias = "FieldNullDef")]
    field_null_def: Vec<String>,
    #[serde(alias = "NullValueOptEnclosed")]
    null_value_opt_enclosed: bool,
    #[serde(alias = "DiskQuota")]
    disk_quota: i64,
    #[serde(alias = "Checksum")]
    checksum: String,
    #[serde(alias = "MaxWriteSpeed")]
    max_write_speed: i64,
    #[serde(alias = "MaxEngineSize")]
    max_engine_size: i64,
    #[serde(rename = "OnDupKey", alias = "on_dup_key")]
    on_dup_key: String,
    #[serde(alias = "InImportInto")]
    in_import_into: bool,
    #[serde(rename = "DataSourceType", alias = "data_source_type")]
    data_source_type: String,
    #[serde(alias = "IsRaftKV2")]
    is_raft_kv2: bool,
    #[serde(alias = "SpecifiedOptionNames")]
    specified_option_names: HashMap<String, serde_json::Value>,
    #[serde(rename = "FieldsTerminatedBy", alias = "fields_terminated_by")]
    fields_terminated_by: String,
    #[serde(rename = "FieldsEnclosedBy", alias = "fields_enclosed_by")]
    fields_enclosed_by: String,
    #[serde(rename = "FieldsEscapedBy", alias = "fields_escaped_by")]
    fields_escaped_by: String,
    #[serde(rename = "FieldsOptEnclosed", alias = "fields_opt_enclosed")]
    fields_opt_enclosed: bool,
    #[serde(rename = "LinesStartingBy", alias = "lines_starting_by")]
    lines_starting_by: String,
    #[serde(rename = "LinesTerminatedBy", alias = "lines_terminated_by")]
    lines_terminated_by: String,
    #[serde(alias = "Charset")]
    charset: Option<String>,
    #[serde(alias = "IgnoreLines")]
    ignore_lines: u64,
    #[serde(alias = "ThreadCnt")]
    thread_count: usize,
    #[serde(alias = "MaxNodeCnt")]
    max_node_count: i32,
    #[serde(alias = "SplitFile")]
    split_file: bool,
    #[serde(alias = "MaxRecordedErrors")]
    max_recorded_errors: i64,
    #[serde(alias = "Detached")]
    detached: bool,
    #[serde(alias = "DisableTiKVImportMode")]
    disable_tikv_import_mode: bool,
    #[serde(alias = "CloudStorageURI")]
    cloud_storage_uri: String,
    #[serde(alias = "DisablePrecheck")]
    disable_precheck: bool,
    #[serde(alias = "GroupKey")]
    group_key: String,
    #[serde(alias = "DistSQLScanConcurrency")]
    distsql_scan_concurrency: usize,
    #[serde(alias = "User")]
    user: String,
    #[serde(alias = "TotalFileSize")]
    total_file_size: i64,
    #[serde(alias = "ForceMergeStep")]
    force_merge_step: bool,
    #[serde(alias = "ManualRecovery")]
    manual_recovery: bool,
    #[serde(alias = "Keyspace")]
    keyspace: String,
    #[serde(alias = "UseNewCollate")]
    use_new_collate: Option<bool>,
}

impl From<&importer::Plan> for PlanWire {
    fn from(plan: &importer::Plan) -> Self {
        Self {
            query_source: plan.QuerySource.as_deref().cloned(),
            db_name: plan.DBName.clone(),
            db_id: plan.DBID,
            table_info: plan.TableInfo.as_deref().cloned(),
            desired_table_info: plan.DesiredTableInfo.as_deref().cloned(),
            table_id: plan.TableInfo.as_ref().map(|table| table.ID),
            table_name: plan.TableInfo.as_ref().map(|table| table.Name.O.clone()),
            path: plan.Path.clone(),
            format: plan.Format.clone(),
            restrictive: plan.Restrictive,
            location_id: plan.LocationID.clone(),
            sql_mode: plan.SQLMode.0,
            important_sys_vars: plan.ImportantSysVars.clone(),
            field_null_def: plan.FieldNullDef.clone(),
            null_value_opt_enclosed: plan.NullValueOptEnclosed,
            disk_quota: plan.DiskQuota.0,
            checksum: match plan.Checksum {
                importer::PostOpLevel::Off => "off",
                importer::PostOpLevel::Optional => "optional",
                importer::PostOpLevel::Required => "required",
            }
            .to_owned(),
            max_write_speed: plan.MaxWriteSpeed.0,
            max_engine_size: plan.MaxEngineSize.0,
            on_dup_key: if plan.OnDupKey == importer::OnDupKeyModeCapture {
                "capture"
            } else {
                "error"
            }
            .to_owned(),
            in_import_into: plan.InImportInto,
            data_source_type: if plan.DataSourceType == importer::DataSourceTypeQuery {
                "query"
            } else {
                "file"
            }
            .to_owned(),
            is_raft_kv2: plan.IsRaftKV2,
            specified_option_names: plan
                .SpecifiedOptionNames
                .iter()
                .map(|name| (name.clone(), serde_json::Value::Null))
                .collect(),
            fields_terminated_by: plan.LineFieldsInfo.FieldsTerminatedBy.clone(),
            fields_enclosed_by: plan.LineFieldsInfo.FieldsEnclosedBy.clone(),
            fields_escaped_by: plan.LineFieldsInfo.FieldsEscapedBy.clone(),
            fields_opt_enclosed: plan.LineFieldsInfo.FieldsOptEnclosed,
            lines_starting_by: plan.LineFieldsInfo.LinesStartingBy.clone(),
            lines_terminated_by: plan.LineFieldsInfo.LinesTerminatedBy.clone(),
            charset: plan.Charset.clone(),
            ignore_lines: plan.IgnoreLines,
            thread_count: plan.ThreadCnt,
            max_node_count: plan.MaxNodeCnt,
            split_file: plan.SplitFile,
            max_recorded_errors: plan.MaxRecordedErrors,
            detached: plan.Detached,
            disable_tikv_import_mode: plan.DisableTiKVImportMode,
            cloud_storage_uri: plan.CloudStorageURI.clone(),
            disable_precheck: plan.DisablePrecheck,
            group_key: plan.GroupKey.clone(),
            distsql_scan_concurrency: plan.DistSQLScanConcurrency,
            user: plan.User.clone(),
            total_file_size: plan.TotalFileSize,
            force_merge_step: plan.ForceMergeStep,
            manual_recovery: plan.ManualRecovery,
            keyspace: plan.Keyspace.clone(),
            use_new_collate: plan.UseNewCollate,
        }
    }
}

impl From<PlanWire> for importer::Plan {
    fn from(plan: PlanWire) -> Self {
        let table_info = plan.table_info.or_else(|| {
            plan.table_id.map(|id| model::TableInfo {
                ID: id,
                Name: ast::NewCIStr(plan.table_name.as_deref().unwrap_or_default()),
                ..Default::default()
            })
        });
        importer::Plan {
            QuerySource: plan.query_source.map(Arc::new),
            DBName: plan.db_name,
            DBID: plan.db_id,
            TableInfo: table_info.map(Arc::new),
            DesiredTableInfo: plan.desired_table_info.map(Arc::new),
            Path: plan.path,
            Format: plan.format,
            Restrictive: plan.restrictive,
            LocationID: plan.location_id,
            SQLMode: astersql_parser_mysql::r#const::SQLMode(plan.sql_mode),
            ImportantSysVars: plan.important_sys_vars,
            FieldNullDef: plan.field_null_def,
            NullValueOptEnclosed: plan.null_value_opt_enclosed,
            DiskQuota: importer::ByteSize(plan.disk_quota),
            Checksum: match plan.checksum.as_str() {
                "off" => importer::PostOpLevel::Off,
                "optional" => importer::PostOpLevel::Optional,
                _ => importer::PostOpLevel::Required,
            },
            MaxWriteSpeed: importer::ByteSize(plan.max_write_speed),
            MaxEngineSize: importer::ByteSize(plan.max_engine_size),
            OnDupKey: if plan.on_dup_key == "capture" {
                importer::OnDupKeyModeCapture
            } else {
                importer::OnDupKeyModeError
            },
            InImportInto: plan.in_import_into,
            DataSourceType: if plan.data_source_type == "query" {
                importer::DataSourceTypeQuery
            } else {
                importer::DataSourceTypeFile
            },
            IsRaftKV2: plan.is_raft_kv2,
            SpecifiedOptionNames: plan.specified_option_names.into_keys().collect(),
            LineFieldsInfo: importer::LineFieldsInfo {
                FieldsTerminatedBy: plan.fields_terminated_by,
                FieldsEnclosedBy: plan.fields_enclosed_by,
                FieldsEscapedBy: plan.fields_escaped_by,
                FieldsOptEnclosed: plan.fields_opt_enclosed,
                LinesStartingBy: plan.lines_starting_by,
                LinesTerminatedBy: plan.lines_terminated_by,
            },
            Charset: plan.charset,
            IgnoreLines: plan.ignore_lines,
            ThreadCnt: plan.thread_count,
            MaxNodeCnt: plan.max_node_count,
            SplitFile: plan.split_file,
            MaxRecordedErrors: plan.max_recorded_errors,
            Detached: plan.detached,
            DisableTiKVImportMode: plan.disable_tikv_import_mode,
            CloudStorageURI: plan.cloud_storage_uri,
            DisablePrecheck: plan.disable_precheck,
            GroupKey: plan.group_key,
            DistSQLScanConcurrency: plan.distsql_scan_concurrency,
            User: plan.user,
            TotalFileSize: plan.total_file_size,
            ForceMergeStep: plan.force_merge_step,
            ManualRecovery: plan.manual_recovery,
            Keyspace: plan.keyspace,
            UseNewCollate: plan.use_new_collate,
            ..Default::default()
        }
    }
}

/// TaskMeta 的 serde 线格式结构。
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct TaskMetaWire {
    #[serde(rename = "JobID", alias = "job_id")]
    job_id: i64,
    #[serde(rename = "Plan", alias = "plan")]
    plan: PlanWire,
    #[serde(rename = "Stmt", alias = "stmt")]
    stmt: String,
    #[serde(rename = "Summary", alias = "summary")]
    summary: SummaryWire,
    #[serde(rename = "EligibleInstances", alias = "eligible_instances")]
    eligible_instances: Option<Vec<ServerInfo>>,
    #[serde(rename = "ChunkMap", alias = "chunk_map")]
    chunk_map: Option<HashMap<i32, Vec<ChunkWire>>>,
    #[serde(alias = "PreparedMetaExternalPath")]
    prepared_meta_external_path: String,
}

impl TaskMeta {
    /// 序列化为 JSON 字节。
    pub fn Marshal(&self) -> Result<Vec<u8>, errors::SharedError> {
        let wire = TaskMetaWire {
            job_id: self.JobID,
            plan: (&self.Plan).into(),
            stmt: self.Stmt.clone(),
            summary: (&self.Summary).into(),
            eligible_instances: (!self.EligibleInstances.is_empty())
                .then(|| self.EligibleInstances.clone()),
            chunk_map: (!self.ChunkMap.is_empty()).then(|| {
                self.ChunkMap
                    .iter()
                    .map(|(id, chunks)| (*id, chunks.iter().map(ChunkWire::from).collect()))
                    .collect()
            }),
            prepared_meta_external_path: self.PreparedMetaExternalPath.clone(),
        };
        serde_json::to_vec(&wire).map_err(|error| errors::New(error.to_string()))
    }

    /// 从 JSON 字节反序列化；校验 source_type/compression 枚举合法性。
    pub fn Unmarshal(bytes: &[u8]) -> Result<Self, errors::SharedError> {
        let wire: TaskMetaWire =
            serde_json::from_slice(bytes).map_err(|error| errors::New(error.to_string()))?;
        let chunk_map = wire
            .chunk_map
            .unwrap_or_default()
            .into_iter()
            .map(|(id, chunks)| {
                chunks
                    .into_iter()
                    .map(importer::Chunk::try_from)
                    .collect::<Result<Vec<_>, _>>()
                    .map(|chunks| (id, chunks))
            })
            .collect::<Result<HashMap<_, _>, _>>()?;
        Ok(Self {
            JobID: wire.job_id,
            Plan: wire.plan.into(),
            Stmt: wire.stmt,
            Summary: wire.summary.into(),
            EligibleInstances: wire.eligible_instances.unwrap_or_default(),
            ChunkMap: chunk_map,
            PreparedMetaExternalPath: wire.prepared_meta_external_path,
        })
    }
}
