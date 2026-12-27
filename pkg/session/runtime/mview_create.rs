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

use super::*;
use astersql_meta_model::{MaterializedViewInfo, TableInfo, TimeZoneLocation};
use astersql_parser_mysql::r#type as mysql;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn attributes(input: &str) -> SessionResult<(i64, i64, bool)> {
    let (mut warning, mut overdue, mut failed) = (0, 0, false);
    let mut seen = BTreeSet::new();
    if input.trim().is_empty() {
        return Ok((warning, overdue, failed));
    }
    for item in input.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err(SessionError::new(
                "invalid ATTRIBUTES format: empty key-value pair",
            ));
        }
        let (k, v) = item
            .split_once('=')
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim()))
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .ok_or_else(|| SessionError::new(format!("invalid ATTRIBUTES format: {item:?}")))?;
        if !seen.insert(k.clone()) {
            return Err(SessionError::new(format!("duplicate ATTRIBUTES key: {k}")));
        }
        let invalid = |reason: &str| {
            SessionError::new(format!("invalid ATTRIBUTES value for {k}: {v} ({reason})"))
        };
        let seconds = || {
            v.parse::<i64>()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| invalid("must be non-negative integer seconds"))
        };
        match k.as_str() {
            "mview_alert_warning" => warning = seconds()?,
            "mview_alert_overdue" => overdue = seconds()?,
            "mview_alert_refresh_failed" => {
                failed = match v.to_ascii_lowercase().as_str() {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(invalid("must be yes or no")),
                }
            }
            _ => {
                return Err(SessionError::new(format!(
                    "unsupported ATTRIBUTES key: {k}"
                )));
            }
        }
    }
    if overdue > 0 && warning > overdue {
        return Err(SessionError::new(format!(
            "invalid ATTRIBUTES: mview_alert_warning ({warning}) must be less than or equal to mview_alert_overdue ({overdue})"
        )));
    }
    Ok((warning, overdue, failed))
}

#[derive(Default)]
struct Predicate {
    columns: BTreeSet<String>,
    volatile: bool,
}
impl ast::ExprNodeVisitor for Predicate {
    fn Enter(&mut self, e: &ast::ExprNode) -> (ast::ExprNode, bool) {
        match &e.Kind {
            ast::ExprKind::Column(c) => {
                self.columns.insert(c.Name.L.clone());
            }
            ast::ExprKind::Function { FnName, .. } => {
                self.volatile |= astersql_expression::is_unfoldable(&FnName.L)
                    || astersql_expression::is_deferred(&FnName.L, false)
            }
            ast::ExprKind::Variable { .. } => self.volatile = true,
            _ => {}
        }
        (e.clone(), false)
    }
    fn Leave(&mut self, e: &ast::ExprNode) -> (ast::ExprNode, bool) {
        (e.clone(), true)
    }
}

// Follow validateCreateMaterializedViewQuery before resolving the SELECT plan.
// The index follows GROUP BY order, including renamed output columns.
fn group_index(
    sel: &ast::SelectStmt,
    cols: &[ast::CIStr],
    base: &TableInfo,
    tracked: &[ast::CIStr],
) -> SessionResult<ast::Constraint> {
    use ast::ExprKind as E;
    for (present, clause) in [
        (
            sel.Distinct || sel.SelectStmtOpts.Distinct,
            "SELECT DISTINCT",
        ),
        (sel.Having.is_some(), "HAVING clause"),
        (!sel.OrderBy.is_empty(), "ORDER BY clause"),
        (sel.Limit.is_some(), "LIMIT clause"),
        (sel.GroupByRollup, "GROUP BY WITH ROLLUP"),
    ] {
        if present {
            return Err(SessionError::new(format!(
                "CREATE MATERIALIZED VIEW does not support {clause}"
            )));
        }
    }
    if sel.GroupBy.is_empty() {
        return Err(SessionError::new(
            "CREATE MATERIALIZED VIEW requires GROUP BY clause",
        ));
    }
    let column = |name: &str| {
        base.Columns
            .iter()
            .find(|c| c.Name.L == name)
            .ok_or_else(|| SessionError::new(format!("unknown column {name}")))
    };
    let mut groups = Vec::new();
    let mut primary = true;
    for item in &sel.GroupBy {
        let E::Column(c) = &item.Expr.Kind else {
            return Err(SessionError::new(
                "GROUP BY expression is not supported in CREATE MATERIALIZED VIEW",
            ));
        };
        if groups.contains(&c.Name.L.as_str()) {
            return Err(SessionError::new(
                "duplicate GROUP BY column is not supported in CREATE MATERIALIZED VIEW",
            ));
        }
        groups.push(c.Name.L.as_str());
        primary &= mysql::HasNotNullFlag(column(&c.Name.L)?.GetFlag());
    }
    let mut predicate = Predicate::default();
    if let Some(filter) = &sel.Where {
        filter.Accept(&mut predicate);
        if predicate.volatile {
            return Err(SessionError::new(
                "CREATE MATERIALIZED VIEW WHERE clause must be deterministic",
            ));
        }
    }
    let mut used = predicate.columns;
    let mut projections = BTreeMap::new();
    let mut counts = BTreeSet::new();
    let mut sums = BTreeSet::new();
    let mut star = false;
    let mut minmax = false;
    for (i, field) in sel.Fields.Fields.iter().enumerate() {
        match field.Expr.as_ref().map(|e| &e.Kind) {
            Some(E::Column(c)) => {
                if !groups.contains(&c.Name.L.as_str()) {
                    return Err(SessionError::new(
                        "non-aggregated column must appear in GROUP BY clause",
                    ));
                }
                if projections.insert(c.Name.L.as_str(), i).is_some() {
                    return Err(SessionError::new(
                        "duplicate GROUP BY column in SELECT list is not supported in CREATE MATERIALIZED VIEW",
                    ));
                }
                used.insert(c.Name.L.clone());
            }
            Some(E::AggregateFunction {
                Name,
                Args,
                Distinct,
                Filter,
                ..
            }) => {
                let agg = Name.to_lowercase();
                if *Distinct
                    || Filter.is_some()
                    || !matches!(agg.as_str(), "sum" | "max" | "min" | "count")
                {
                    return Err(SessionError::new(format!(
                        "unsupported aggregate function {Name} in CREATE MATERIALIZED VIEW"
                    )));
                }
                let [arg] = Args.as_slice() else {
                    return Err(SessionError::new(
                        "aggregate function must have exactly one argument in CREATE MATERIALIZED VIEW",
                    ));
                };
                if agg == "count" && matches!(&arg.Kind,E::Value(v) if v=="1" || v=="*") {
                    star = true;
                    continue;
                }
                let E::Column(c) = &arg.Kind else {
                    return Err(SessionError::new(
                        "aggregate function only supports column argument in CREATE MATERIALIZED VIEW",
                    ));
                };
                let col = column(&c.Name.L)?;
                used.insert(c.Name.L.clone());
                match agg.as_str() {
                    "count" => {
                        counts.insert(&c.Name.L);
                    }
                    "sum" => {
                        if matches!(
                            col.GetType(),
                            mysql::TypeDate
                                | mysql::TypeDatetime
                                | mysql::TypeTimestamp
                                | mysql::TypeDuration
                        ) {
                            return Err(SessionError::new(
                                "CREATE MATERIALIZED VIEW does not support SUM on DATE/DATETIME/TIMESTAMP/TIME column",
                            ));
                        }
                        if !mysql::HasNotNullFlag(col.GetFlag()) {
                            sums.insert(&c.Name.L);
                        }
                    }
                    _ => minmax = true,
                }
            }
            _ => {
                return Err(SessionError::new(
                    "unsupported SELECT expression in CREATE MATERIALIZED VIEW",
                ));
            }
        }
    }
    if !star {
        return Err(SessionError::new(
            "CREATE MATERIALIZED VIEW must contain count(*)/count(1)",
        ));
    }
    if let Some(name) = sums.difference(&counts).next() {
        return Err(SessionError::new(format!(
            "CREATE MATERIALIZED VIEW SUM on nullable column {name} requires matching COUNT({name}) in SELECT list"
        )));
    }
    let mut keys = Vec::new();
    for &name in &groups {
        let i = *projections.get(name).ok_or_else(|| {
            SessionError::new(format!("GROUP BY column {name} must appear in SELECT list"))
        })?;
        let output = cols.get(i).ok_or_else(|| {
            SessionError::new("materialized view column count does not match query output")
        })?;
        keys.push(ast::IndexPartSpecification {
            Column: Some(ast::ColumnName {
                Name: output.clone(),
                ..Default::default()
            }),
            Length: -1,
            ..Default::default()
        });
    }
    if minmax
        && !astersql_util_mviewutil::HasIndexWithPrefixCoveringColumns(
            Some(base),
            &groups,
            "",
            true,
        )
    {
        return Err(SessionError::new(
            "CREATE MATERIALIZED VIEW with MIN/MAX requires base table index whose leading columns cover all GROUP BY columns",
        ));
    }
    for name in used {
        if !tracked.iter().any(|c| c.L == name) {
            return Err(SessionError::new(format!(
                "materialized view log does not contain column {name}"
            )));
        }
    }
    Ok(ast::Constraint {
        Tp: if primary {
            ast::ConstraintType::PrimaryKey
        } else {
            ast::ConstraintType::Unique
        },
        Keys: keys,
        ..Default::default()
    })
}

impl ConcreteSession {
    pub(super) fn mview_duplicate(&self, db: &str, name: &str, ignore: bool) -> SessionResult<()> {
        let message = format!("Table '{db}.{name}' already exists");
        if !ignore {
            return Err(SessionError::new(format!("[schema:1050]{message}")));
        }
        self.state
            .borrow_mut()
            .current_warnings
            .push(SessionWarning::note_with_code(1050, message));
        Ok(())
    }

    pub(super) fn execute_create_mview(
        &self,
        create: &ast::CreateMaterializedViewStmt,
    ) -> SessionResult<()> {
        use astersql_meta_model::group_3::{ACTION_CREATE_MATERIALIZED_VIEW, DDLReorgMeta, Job};
        let name = create
            .ViewName
            .as_ref()
            .ok_or_else(|| SessionError::new("missing materialized view name"))?;
        let db = if name.Schema.L.is_empty() {
            self.current_database()
        } else {
            name.Schema.L.clone()
        };
        if create.IfNotExists && self.domain.table_by_name(&db, &name.Name.L).is_ok() {
            return self.mview_duplicate(&db, &name.Name.O, true);
        }
        let node = create
            .Select
            .as_deref()
            .ok_or_else(|| SessionError::new("missing SELECT"))?;
        astersql_util_mviewutil::CheckMaterializedViewSelect(node)
            .map_err(|e| SessionError::new(e.to_string()))?;
        let sel = node
            .as_any()
            .downcast_ref::<ast::SelectStmt>()
            .ok_or_else(|| SessionError::new("CREATE MATERIALIZED VIEW requires SELECT"))?;
        let single = || SessionError::new("CREATE MATERIALIZED VIEW requires a single base table");
        let from = &sel.From.as_ref().ok_or_else(single)?.TableRefs;
        let Some(ast::ResultSetNode::TableSource(source)) = from.Left.as_deref() else {
            return Err(single());
        };
        if from.Right.is_some() {
            return Err(single());
        }
        let src = &source.Source;
        let schema = if src.Schema.L.is_empty() {
            self.current_database()
        } else {
            src.Schema.L.clone()
        };
        if schema != db {
            return Err(SessionError::new(
                "materialized view and base table must be in the same database",
            ));
        }
        if let Some(user) = self.login_user.as_deref() {
            let host = self
                .authenticated_host
                .as_deref()
                .or(self.login_host.as_deref())
                .unwrap_or("%");
            for (privilege, object, command) in [
                (
                    astersql_privilege_privileges::CreatePriv,
                    &name.Name,
                    "CREATE",
                ),
                (
                    astersql_privilege_privileges::SelectPriv,
                    &src.Name,
                    "SELECT",
                ),
            ] {
                if !runtime_privilege_handle(&self.domain)
                    .Get()
                    .RequestVerification(
                        &self.active_roles.borrow(),
                        user,
                        host,
                        &db,
                        &object.L,
                        "",
                        privilege,
                    )
                {
                    return Err(SessionError::new(format!(
                        "[planner:1142]{command} command denied to user '{user}'@'{host}' for table '{}'",
                        object.O
                    )));
                }
            }
        }
        use astersql_ddl::persistent_create_materialized_view as create_mv;
        let schema = self.domain.info_schema();
        let base = schema
            .ModelTableInfoByName(
                &astersql_infoschema::CiString::new(&db),
                &astersql_infoschema::CiString::new(&src.Name.L),
            )
            .map_err(|e| {
                if e.code == "ErrNoSuchTable" {
                    SessionError::new(format!(
                        "[schema:1146]Table '{db}.{}' doesn't exist",
                        src.Name.O
                    ))
                } else {
                    session_error("resolve materialized view base", e)
                }
            })?;
        create_mv::validate_source_state(&db, &base).map_err(SessionError::new)?;
        create_mv::validate_nesting_depth(&base, |id| {
            schema
                .TableByID(id)
                .ok_or_else(|| format!("[schema:1146]Table '{db}.(Table ID {id})' doesn't exist"))?
                .ModelMeta()
                .map(|t| (*t).clone())
                .map_err(|e| e.to_string())
        })
        .map_err(SessionError::new)?;
        let log_id = base.MaterializedViewBase.as_ref().map_or(0, |b| b.MLogID);
        if log_id == 0 {
            return Err(SessionError::new(format!(
                "materialized view log does not exist for source object {db}.{}",
                base.Name.O
            )));
        }
        let log = schema
            .TableByID(log_id)
            .ok_or_else(|| {
                SessionError::new(format!(
                    "materialized view log id {log_id} does not exist for source object {db}.{}",
                    base.Name.O
                ))
            })?
            .ModelMeta()
            .map_err(|e| session_error("resolve materialized view log", e))?;
        let tracked =
            create_mv::validate_source_log(&db, &base, &log).map_err(SessionError::new)?;
        let index = group_index(sel, &create.Cols, &base, &tracked.Columns)?;
        let (warning, overdue, failed) = attributes(&create.Attributes)?;
        let refresh = create.Refresh.as_ref();
        let (start, next) = self.schedule_metadata(
            refresh.and_then(|r| r.StartWith.as_ref()),
            refresh.and_then(|r| r.Next.as_ref()),
            "REFRESH",
        )?;
        let version = self
            .domain
            .storage()
            .with_storage(|s| s.CurrentVersion("global"))
            .map_err(|e| session_error("get materialized view read version", e))?
            .Ver;
        let sql = ast::sql_restore::restore_select_stmt(sel).map_err(SessionError::new)?;
        let plan = astersql_parser::New()
            .ParseOneStmt(&sql, "", "")
            .map_err(|e| session_error("parse materialized view SELECT", e))?
            .into_any()
            .downcast::<ast::SelectStmt>()
            .map_err(|_| single())?;
        let executor = self
            .compile_mview_source(*plan, version)
            .map_err(|e| SessionError::new(e.to_string()))?;
        if executor.Schema().len() != create.Cols.len() {
            return Err(SessionError::new(format!(
                "materialized view column count {} does not match query output {}",
                create.Cols.len(),
                executor.Schema().len()
            )));
        }
        let cols = create
            .Cols
            .iter()
            .zip(executor.Schema())
            .map(|(col, out)| {
                let mut tp = out.field_type.clone();
                tp.DelFlag(
                    mysql::PriKeyFlag
                        | mysql::UniqueKeyFlag
                        | mysql::MultipleKeyFlag
                        | mysql::AutoIncrementFlag
                        | mysql::OnUpdateNowFlag,
                );
                ast::ColumnDef {
                    Name: ast::ColumnName {
                        Name: col.clone(),
                        ..Default::default()
                    },
                    Tp: tp,
                    Options: vec![],
                }
            })
            .collect();
        let context = astersql_meta_metabuild::NewContext::<(), std::convert::Infallible>(vec![
            astersql_meta_metabuild::WithClusteredIndexDefMode(
                self.state.borrow().clustered_index_def_mode,
            ),
        ]);
        let mut table = astersql_ddl::BuildTableInfoFromAST(
            &context,
            &ast::CreateTableStmt {
                Table: name.clone(),
                Cols: cols,
                Constraints: vec![index],
                Options: create.Options.clone(),
                ..Default::default()
            },
        )
        .map_err(|e| session_error("build materialized view", e))?;
        let mode = astersql_parser_mysql::r#const::GetSQLMode(&self.state.borrow().sql_mode)
            .map_err(|e| session_error("parse SQL mode", e))?;
        let (zone, offset) = match *self.time_zone.borrow() {
            super::session::RuntimeTimeZone::Named(z) => (z.name().to_owned(), 0),
            super::session::RuntimeTimeZone::Fixed(z) => (String::new(), z.local_minus_utc()),
        };
        let location = TimeZoneLocation {
            name: zone,
            offset,
            ..Default::default()
        };
        let precision = self
            .session_vars
            .GetSystemVar("div_precision_increment")
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| SessionError::new("invalid div_precision_increment"))?;
        table.State = astersql_meta_model::SchemaState::None;
        table.Comment = create.Comment.clone();
        table.MaterializedView = Some(MaterializedViewInfo {
            BaseTableIDs: vec![base.ID],
            InitBuildState: astersql_meta_model::MViewInitBuildBuilding,
            SQLContent: sql,
            DefinitionSQLMode: mode,
            DefinitionDivPrecisionIncrement: precision,
            DefinitionTimeZone: location.clone(),
            RefreshMethod: "FAST".into(),
            RefreshStartWith: start,
            RefreshNext: next,
            RefreshScheduleSQLMode: mode,
            AlertWarningSec: warning,
            AlertOverdueSec: overdue,
            AlertRefreshFailed: failed,
        });
        let mut job = Job {
            tp: ACTION_CREATE_MATERIALIZED_VIEW,
            check_schema_read_only: !self.can_bypass_restricted_read_only(false),
            schema_id: base.DBID,
            involving_schema_info: [&table.Name, &base.Name, &log.Name]
                .into_iter()
                .map(|name| astersql_meta_model::group_3::InvolvingSchemaInfo {
                    database: db.to_lowercase(),
                    table: name.L.clone(),
                    ..Default::default()
                })
                .collect(),
            schema_name: db,
            table_name: name.Name.L.clone(),
            sql_mode: mode.0 as u64,
            reorg_meta: Some(DDLReorgMeta {
                SQLMode: mode.0 as u64,
                Location: Some(Box::new(location)),
                ..Default::default()
            }),
            raw_args: serde_json::to_vec(
                &serde_json::json!({"table_info":table,"mlog_table_ids":[log_id]}),
            )
            .map_err(|e| session_error("encode view job", e))?,
            ..Default::default()
        };
        #[cfg(test)]
        astersql_testkit_testfailpoint::inject_value("beforeCreateMViewSubmit", &name.Name.L);
        let result = self
            .domain
            .ddl()
            .ok_or_else(|| SessionError::new("normal DDL service unavailable"))?
            .submit_persistent_job(&mut job);
        if let Err(error) = result {
            if create.IfNotExists && error.contains("[schema:1050]") {
                return self.mview_duplicate(&job.schema_name, &name.Name.O, true);
            }
            return Err(SessionError::new(error));
        }
        self.domain
            .refresh_materialized_view_metadata()
            .map_err(|e| session_error("reload materialized view", e))?;
        self.update_self_version_with_retry()
    }
}
