// Copyright 2026 AsterSQL.
// Copyright 2019 PingCAP, Inc.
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

use crate::*;
use astersql_parser_ast as ast;
use std::sync::Arc;

/// The caller supplies all source IDs, including any tables behind views.
pub struct QueryImportRequest {
    pub SQL: String,
    pub DBName: String,
    pub DBID: i64,
    pub Table: Arc<dyn astersql_table::Table>,
    pub SourceTableIDs: Vec<i64>,
}

impl Plan {
    pub fn InitQuerySource(
        &mut self,
        source: QuerySource,
        node_cpu_count: usize,
    ) -> Result<(), String> {
        if node_cpu_count == 0 {
            return Err("DXF worker CPU count must be positive".into());
        }
        self.DataSourceType = DataSourceTypeQuery;
        self.QuerySource = Some(Arc::new(source));
        self.MaxNodeCnt = 1;
        self.ThreadCnt = node_cpu_count;
        Ok(())
    }
}

/// Build only the import plan. Resolve and execute SELECT on the worker.
pub fn BuildQueryImportPlan(
    ctx: &astersql_kv::Context,
    session: &dyn ImportSessionContext,
    store: &dyn astersql_kv::Storage,
    req: &QueryImportRequest,
    services: LoadDataControllerServices,
    precheck: &mut dyn ImportPrecheckService,
    capture: impl FnOnce() -> Result<(astersql_sessionctx_sessionstates::SessionStates, bool), String>,
) -> Result<Plan, String> {
    let stmt = ParseImportQuery(&req.SQL, session.SQLMode()).map_err(|e| e.to_string())?;
    let input = Input {
        DBName: req.DBName.clone(),
        DBID: req.DBID,
        TableInfo: Some(Arc::new(req.Table.Meta().clone())),
        Format: stmt.Format,
        DataSourceType: DataSourceTypeQuery,
        ColumnsAndUserVars: stmt.ColumnsAndUserVars,
        ColumnAssignments: stmt.ColumnAssignments,
        Options: ResolveStmtOptions(&stmt.Options)?,
        UseNewCollate: req.Table.UseNewCollate(),
        ..Default::default()
    };
    let local_cpu = std::thread::available_parallelism().map_or(1, usize::from);
    let plan = NewImportPlanFromInput(session, Some(&input), local_cpu)?;
    let args = ASTArgs {
        FileLocRef: ast::FileLocRef::ServerOrRemote,
        ColumnsAndUserVars: input.ColumnsAndUserVars,
        ColumnAssignments: input.ColumnAssignments,
        OnDuplicate: ast::OnDuplicateKeyHandlingType::Replace,
        ..Default::default()
    };
    let resources = services.ResourceCalculator.clone();
    let mut controller = NewLoadDataController(plan, req.Table.clone(), args, services, vec![])?;
    if controller.Plan.IsLocalSort() {
        return Err("IMPORT INTO FROM SELECT without global sort storage is not supported".into());
    }
    let read_ts = store
        .CurrentVersion("global")
        .map_err(|e| e.to_string())?
        .Ver;
    let source = crate::query_source::newQuerySourceAtSnapshot(
        ctx,
        store,
        read_ts,
        req.DBID,
        &req.SourceTableIDs,
        capture,
    )?;
    controller
        .Plan
        .InitQuerySource(source, resources.TargetNodeCPUCnt()?)?;
    controller.CheckRequirements(precheck)?;
    controller.InitTiKVConfigs()?;
    Ok(controller.Plan)
}

pub fn ResolveStmtOptions(options_ast: &[ast::LoadDataOpt]) -> Result<Vec<ImportOption>, String> {
    let mut options = Vec::with_capacity(options_ast.len());
    for option in options_ast {
        let invalid = || format!("invalid value for IMPORT INTO option {}", option.Name);
        let value = match option.Value.as_ref().map(|v| &v.Kind) {
            None => None,
            Some(ast::ExprKind::Value(v)) => Some(match &v.Datum {
                ast::ValueDatum::Int64(n) => ImportOptionValue::Integer(*n),
                ast::ValueDatum::Uint64(n) => {
                    ImportOptionValue::Integer((*n).try_into().map_err(|_| invalid())?)
                }
                ast::ValueDatum::String(s) => ImportOptionValue::String(s.clone()),
                ast::ValueDatum::Bool(b) => ImportOptionValue::Boolean(*b),
                _ => return Err(invalid()),
            }),
            _ => return Err(invalid()),
        };
        options.push(ImportOption {
            Name: option.Name.clone(),
            Value: value,
        });
    }
    Ok(options)
}
