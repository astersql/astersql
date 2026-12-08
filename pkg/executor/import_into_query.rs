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

//! IMPORT INTO FROM SELECT 的 DXF worker 路由、计划准备与结果恢复。

use std::sync::Arc;

use astersql_dxf_framework_proto as proto;
use astersql_dxf_importinto::TaskMeta;
use astersql_errors as errors;
use astersql_executor_importer as importer;

/// NextGen 的 SELECT 在 DXF worker 执行；Classic 继续使用提交会话本地管线。
pub fn RunsQueryOnWorker(has_select: bool, next_generation: bool) -> bool {
    has_select && next_generation
}

/// 将捕获的查询源接到导入计划，并按来源提交限定为单节点、占满节点 CPU。
pub fn PrepareImportQueryPlan(
    plan: &mut importer::Plan,
    source: importer::QuerySource,
    node_cpu_count: usize,
) -> Result<(), errors::SharedError> {
    if !source.InMViewMaintenance {
        return Err(errors::New(
            "IMPORT INTO FROM SELECT outside materialized view maintenance is not supported",
        ));
    }
    if plan.IsLocalSort() {
        return Err(errors::New(
            "IMPORT INTO FROM SELECT without global sort storage is not supported",
        ));
    }
    if node_cpu_count == 0 {
        return Err(errors::New("DXF worker CPU count must be positive"));
    }
    plan.DataSourceType = importer::DataSourceTypeQuery;
    plan.QuerySource = Some(Arc::new(source));
    plan.MaxNodeCnt = 1;
    plan.ThreadCnt = node_cpu_count;
    Ok(())
}

/// 从成功任务的持久化摘要恢复 affected rows 与语句消息。
pub fn QueryTaskResponse(
    job_id: i64,
    task: &proto::Task,
) -> Result<(u64, String), errors::SharedError> {
    if task.State != proto::TaskStateSucceed {
        return Err(errors::New(format!(
            "import task {} stopped in state {}",
            task.ID, task.State
        )));
    }
    let meta = TaskMeta::Unmarshal(&task.Meta)?;
    let rows = u64::try_from(meta.Summary.ImportedRows)
        .map_err(|_| errors::New("import query returned a negative row count"))?;
    Ok((rows, format!("Records: {rows}, ID: {job_id}")))
}
