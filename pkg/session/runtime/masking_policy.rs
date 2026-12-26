// Copyright 2026 AsterSQL.
use super::system_session::SystemSessionPool;
use super::*;
use astersql_meta::masking::{SELECT_SQL, decode, restrict_string};
use astersql_meta_model::group_3 as model;

fn policy_type(expr: &ast::ExprNode) -> String {
    match &expr.Kind {
        ast::ExprKind::Function { FnName, .. }
            if matches!(
                FnName.L.as_str(),
                "mask_full" | "mask_date" | "mask_partial" | "mask_null"
            ) =>
        {
            FnName.L.to_ascii_uppercase()
        }
        _ => "CUSTOM".into(),
    }
}

impl ConcreteSession {
    fn policy_table(
        &self,
        target: &ast::TableName,
        privilege: Option<&str>,
    ) -> SessionResult<(String, Arc<astersql_meta_model::TableInfo>)> {
        let db = if target.Schema.L.is_empty() {
            self.current_database()
        } else {
            target.Schema.L.clone()
        };
        if let Some(user) = self.login_user.as_deref() {
            let host = self
                .authenticated_host
                .as_deref()
                .or(self.login_host.as_deref())
                .unwrap_or("%");
            let manager = runtime_privilege_handle(&self.domain).Get();
            let roles = self.active_roles.borrow();
            if let Some(name) = privilege {
                if !manager.RequestDynamicVerification(&roles, user, host, name, false) {
                    return Err(SessionError::new(format!(
                        "[planner:1227]Access denied; you need (at least one of) the SUPER or {name} privilege(s) for this operation"
                    )));
                }
            } else {
                use astersql_privilege_privileges::{
                    InsertPriv, ReferencesPriv, SelectPriv, UpdatePriv,
                };
                if !manager.RequestVerification(
                    &roles,
                    user,
                    host,
                    &db,
                    &target.Name.L,
                    "",
                    SelectPriv | InsertPriv | UpdatePriv | ReferencesPriv,
                ) {
                    return Err(SessionError::new(format!(
                        "[planner:1142]SELECT command denied to user '{user}'@'{host}' for table '{}'",
                        target.Name.O
                    )));
                }
            }
        }
        let table = self
            .snapshot_table(&self.domain.info_schema(), &db, &target.Name.L)
            .ok_or_else(|| {
                SessionError::new(format!(
                    "[schema:1146]Table '{db}.{}' doesn't exist",
                    target.Name.O
                ))
            })?;
        Ok((db, table))
    }

    fn policies_for_ddl(&self, table: i64) -> SessionResult<Vec<model::MaskingPolicyInfo>> {
        let pool = SystemSessionPool::new(self.domain.clone());
        let rows = pool
            .acquire()
            .map_err(SessionError::new)?
            .query(format!(
                "{SELECT_SQL} WHERE table_id={table} ORDER BY policy_id"
            ))
            .map_err(SessionError::new)?;
        rows.iter()
            .map(|row| decode(row).map_err(SessionError::new))
            .collect()
    }

    pub(super) fn create_masking_policy(
        &self,
        stmt: &ast::CreateMaskingPolicyStmt,
        sql: String,
    ) -> SessionResult<()> {
        let (db, table) = self.policy_table(&stmt.Table, Some("CREATE MASKING POLICY"))?;
        if stmt.OrReplace && stmt.IfNotExists {
            return Err(SessionError::new(
                "CREATE OR REPLACE MASKING POLICY cannot specify IF NOT EXISTS",
            ));
        }
        if stmt.PolicyName.O.contains(['*', '/']) {
            return Err(SessionError::new(
                "Cannot use character * or / in masking policy name",
            ));
        }
        let column = table
            .Columns
            .iter()
            .find(|c| c.Name.L == stmt.Column.Name.L && !c.Hidden)
            .ok_or_else(|| {
                SessionError::new(format!(
                    "[schema:1054]Unknown column '{}' in '{}'",
                    stmt.Column.Name.O, table.Name.O
                ))
            })?;
        let expr = stmt
            .Expr
            .as_ref()
            .ok_or_else(|| SessionError::new("invalid masking policy expression"))?;
        self.validate_policy_expression(expr, column)?;
        let expression = ast::sql_restore::restore_expr(expr).map_err(SessionError::new)?;
        for p in self.policies_for_ddl(table.ID)? {
            if p.Name.L != stmt.PolicyName.L && p.ColumnID != column.ID {
                continue;
            }
            let same = p.Name.L == stmt.PolicyName.L && p.ColumnID == column.ID;
            let message = format!("Masking policy '{}' already exists", p.Name.O);
            if same && stmt.IfNotExists {
                self.set_note(message);
                return Ok(());
            }
            if !same || !stmt.OrReplace {
                return Err(SessionError::new(format!("[ddl:8268]{message}")));
            }
        }
        let now = chrono::Utc::now();
        let p = model::MaskingPolicyInfo {
            DBName: ast::NewCIStr(&db),
            TableName: table.Name.clone(),
            TableID: table.ID,
            Name: stmt.PolicyName.clone(),
            ColumnName: column.Name.clone(),
            ColumnID: column.ID,
            Expression: expression,
            MaskingType: policy_type(expr),
            RestrictOps: stmt.RestrictOps,
            Status: if stmt.MaskingPolicyState.Explicit && !stmt.MaskingPolicyState.Enabled {
                model::MaskingPolicyStatusDisabled
            } else {
                model::MaskingPolicyStatusEnabled
            },
            CreatedAt: now,
            UpdatedAt: now,
            CreatedBy: self
                .login_user
                .as_ref()
                .map(|u| format!("{u}@{}", self.authenticated_host.as_deref().unwrap_or("%")))
                .unwrap_or_default(),
            ..Default::default()
        };
        self.submit_normal_action(
            &db,
            &table.Name.L,
            model::ACTION_CREATE_MASKING_POLICY,
            serde_json::json!({"statement_sql":sql,"policy":p,"replace_on_exist":stmt.OrReplace,"policy_id":0}),
        )
    }

    pub(super) fn alter_masking_policy(
        &self,
        target: &ast::TableName,
        spec: &ast::AlterTableSpec,
        sql: String,
    ) -> SessionResult<()> {
        use ast::AlterTableType::*;
        if spec.Tp == AddMaskingPolicy {
            return self.create_masking_policy(
                &ast::CreateMaskingPolicyStmt {
                    Table: target.clone(),
                    PolicyName: spec.MaskingPolicyName.clone(),
                    Column: spec
                        .MaskingPolicyColumn
                        .clone()
                        .ok_or_else(|| SessionError::new("missing masking policy column"))?,
                    Expr: spec.MaskingPolicyExpr.clone(),
                    RestrictOps: spec.MaskingPolicyRestrictOps,
                    MaskingPolicyState: spec.MaskingPolicyState.clone(),
                    ..Default::default()
                },
                sql,
            );
        }
        let drop = spec.Tp == DropMaskingPolicy;
        let (db, table) = self.policy_table(
            target,
            Some(if drop {
                "DROP MASKING POLICY"
            } else {
                "ALTER MASKING POLICY"
            }),
        )?;
        let name = &spec.MaskingPolicyName;
        let mut p = self
            .policies_for_ddl(table.ID)?
            .into_iter()
            .find(|p| p.Name.L == name.L)
            .ok_or_else(|| {
                SessionError::new(format!("[ddl:8269]Unknown masking policy '{}'", name.O))
            })?;
        if drop {
            return self.submit_normal_action(
                &db,
                &table.Name.L,
                model::ACTION_DROP_MASKING_POLICY,
                serde_json::json!({"statement_sql":sql,"policy_id":p.ID,"policy_name":{"O":name.O,"L":name.L}}),
            );
        }
        let action = match spec.Tp {
            EnableMaskingPolicy => {
                p.Status = model::MaskingPolicyStatusEnabled;
                model::MaskingPolicyAlterEnable
            }
            DisableMaskingPolicy => {
                p.Status = model::MaskingPolicyStatusDisabled;
                model::MaskingPolicyAlterDisable
            }
            ModifyMaskingPolicyExpression => {
                let expr = spec
                    .MaskingPolicyExpr
                    .as_ref()
                    .ok_or_else(|| SessionError::new("missing masking policy expression"))?;
                let column = table
                    .Columns
                    .iter()
                    .find(|c| c.ID == p.ColumnID)
                    .ok_or_else(|| SessionError::new("unknown masking policy column"))?;
                self.validate_policy_expression(expr, column)?;
                p.Expression = ast::sql_restore::restore_expr(expr).map_err(SessionError::new)?;
                p.MaskingType = policy_type(expr);
                model::MaskingPolicyAlterExpression
            }
            ModifyMaskingPolicyRestrictOn => {
                p.RestrictOps = spec.MaskingPolicyRestrictOps;
                model::MaskingPolicyAlterRestrictOn
            }
            _ => return Err(SessionError::new("invalid masking policy action")),
        };
        p.UpdatedAt = chrono::Utc::now();
        self.submit_normal_action(
            &db,
            &table.Name.L,
            model::ACTION_ALTER_MASKING_POLICY,
            serde_json::json!({"statement_sql":sql,"policy":p,"policy_id":p.ID,"alter_action":action}),
        )
    }

    pub(super) fn show_masking_policies(
        &self,
        show: &ast::ShowStmt,
    ) -> SessionResult<ConcreteRecordSet> {
        let (_, table) = self.policy_table(
            show.Table
                .as_ref()
                .ok_or_else(|| SessionError::new("missing SHOW MASKING POLICIES table"))?,
            None,
        )?;
        use astersql_infoschema::{MaskingPolicyStatus as Status, MaskingPolicyType as Kind};
        let mut policies = Vec::new();
        if let Some(schema) = self.masking_schema(table.ID)? {
            for p in schema
                .AllMaskingPolicies()
                .map_err(|e| SessionError::new(e.to_string()))?
            {
                if p.table_id != table.ID {
                    continue;
                }
                let column = table
                    .Columns
                    .iter()
                    .find(|col| col.ID == p.column_id)
                    .ok_or_else(|| SessionError::new("masking policy column missing"))?;
                policies.push((column.Name.clone(), p));
            }
        }
        policies.sort_by(|(a, p), (b, q)| (&a.L, &p.name.lower).cmp(&(&b.L, &q.name.lower)));
        let names = [
            "Policy_name",
            "Column_name",
            "Expression",
            "Status",
            "Function_type",
            "Restrict_on",
        ]
        .map(str::to_owned);
        let mut rows = vec![];
        for (column, p) in policies {
            let kind = match p.policy_type {
                Kind::Full => "MASK_FULL",
                Kind::Partial => "MASK_PARTIAL",
                Kind::Null => "MASK_NULL",
                Kind::Date => "MASK_DATE",
                Kind::Custom => "CUSTOM",
            };
            let row = vec![
                p.name.original.clone(),
                column.O,
                p.expression.clone(),
                if p.status == Status::Enabled {
                    "ENABLED".into()
                } else {
                    "DISABLED".into()
                },
                kind.into(),
                restrict_string(p.restrict_ops.0),
            ];
            if let Some(filter) = &show.Where {
                let values = names
                    .iter()
                    .zip(&row)
                    .map(|(k, v)| (k.to_lowercase(), Some(v.clone())))
                    .collect();
                if relational_truth(relational_expression_value(filter, &values)?.as_deref())
                    != Some(true)
                {
                    continue;
                }
            }
            rows.push(row);
        }
        Ok(ConcreteRecordSet::new(names.to_vec(), rows))
    }
}

struct PolicyLoader(std::sync::Weak<Domain>);
impl astersql_infoschema::MaskingPolicyLoader for PolicyLoader {
    fn load(
        &self,
        tables: &[i64],
        ts: u64,
    ) -> Result<Vec<astersql_infoschema::MaskingPolicyInfo>, astersql_infoschema::InfoSchemaError>
    {
        use astersql_infoschema::{
            CiString, InfoSchemaError, MaskingPolicyInfo, MaskingPolicyRestrictOps,
        };
        let error = |message: String| InfoSchemaError {
            code: if message.starts_with("[schema:1146]") {
                "ErrNoSuchTable"
            } else {
                "ErrMaskingPolicyLoad"
            },
            message,
        };
        let domain = self
            .0
            .upgrade()
            .ok_or_else(|| error("domain closed".into()))?;
        let pool = SystemSessionPool::new(domain);
        let mut sql = SELECT_SQL.to_owned();
        if !tables.is_empty() {
            let ids = tables
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            sql.push_str(&format!(" WHERE table_id IN ({ids})"));
        }
        sql.push_str(" ORDER BY table_id, column_id, policy_id");
        let rows = pool
            .acquire()
            .map_err(error)?
            .read_masking_snapshot(ts, sql)
            .map_err(error)?;
        rows.iter()
            .map(|row| {
                let p = decode(row).map_err(error)?;
                Ok(MaskingPolicyInfo {
                    id: p.ID,
                    name: CiString::new(p.Name.O),
                    table_id: p.TableID,
                    column_id: p.ColumnID,
                    expression: p.Expression,
                    restrict_ops: MaskingPolicyRestrictOps(p.RestrictOps),
                    status: astersql_infoschema::infoschema::maskingPolicyStatusFromString(
                        p.Status.String(),
                    )?,
                    policy_type: astersql_infoschema::infoschema::maskingPolicyTypeFromString(
                        &p.MaskingType,
                    )?,
                })
            })
            .collect()
    }
}

// Cache only parsed, unbound trees. Column type, role and user are bound on
// each use so an MDL replacement or SET ROLE cannot reuse a folded decision.
#[derive(Default)]
pub(super) struct ExpressionCache {
    version: i64,
    sql_mode: String,
    parsed: HashMap<String, ast::ExprNode>,
}

type Values = HashMap<String, Option<String>>;
#[derive(Default)]
pub(super) struct ProjectionInputs(Vec<Values>);
impl ProjectionInputs {
    const KEY: &'static str = "\0masking_source";
    pub(super) fn retain(&mut self, input: &Values, output: &mut Values) {
        output.insert(Self::KEY.into(), Some(self.0.len().to_string()));
        self.0.push(input.clone());
    }
    fn source(&self, output: &Values) -> Option<&Values> {
        self.0
            .get(output.get(Self::KEY)?.as_deref()?.parse::<usize>().ok()?)
    }
}

fn parse_policy(sql: &str) -> SessionResult<ast::ExprNode> {
    let node = astersql_parser::New()
        .ParseOneStmt(&format!("SELECT {sql}"), "", "")
        .map_err(|_| SessionError::new("invalid masking policy expression"))?;
    let select = node
        .as_any()
        .downcast_ref::<ast::SelectStmt>()
        .filter(|s| s.From.is_none() && s.Fields.Fields.len() == 1)
        .ok_or_else(|| SessionError::new("invalid masking policy expression"))?;
    select.Fields.Fields[0]
        .Expr
        .clone()
        .ok_or_else(|| SessionError::new("invalid masking policy expression"))
}

impl ConcreteSession {
    fn masking_schema(&self, table: i64) -> SessionResult<Option<astersql_infoschema::SchemaRef>> {
        let read_ts = {
            let state = self.state.borrow();
            state.snapshot_read_ts.or(state.transaction_stale_read_ts)
        };
        let schema = if let Some(ts) = read_ts.filter(|ts| *ts != 0 && *ts != u64::MAX) {
            self.domain
                .historical_info_schema(ts)
                .map_err(|e| SessionError::new(e.to_string()))?
        } else {
            self.catalog_schema_snapshot()
        };
        if self
            .snapshot_table(&schema, "mysql", "tidb_masking_policy")
            .is_none_or(|t| t.ID == table)
        {
            return Ok(None);
        }
        if schema.MaskingLoader().is_none() {
            schema.InstallMaskingLoader(Arc::new(PolicyLoader(Arc::downgrade(&self.domain))));
        }
        Ok(Some(schema))
    }
    pub(super) fn enabled_policies(
        &self,
        table: &astersql_meta_model::TableInfo,
    ) -> SessionResult<Vec<Arc<astersql_infoschema::MaskingPolicyInfo>>> {
        if self.state.borrow().in_restricted_sql
            || self.sql_dialect() != ast::SqlDialect::MySQL
            || table.ID <= 0
            || table.TempTableType != astersql_meta_model::TempTableNone
        {
            return Ok(vec![]);
        }
        let Some(schema) = self.masking_schema(table.ID)? else {
            return Ok(vec![]);
        };
        if !schema
            .HasMaskingPolicies()
            .map_err(|e| SessionError::new(e.to_string()))?
        {
            return Ok(vec![]);
        }
        let mut policies = Vec::new();
        for column in &table.Columns {
            if let Some(policy) = schema
                .MaskingPolicyByTableColumn(table.ID, column.ID)
                .map_err(|e| SessionError::new(e.to_string()))?
                && policy.status == astersql_infoschema::MaskingPolicyStatus::Enabled
            {
                policies.push(policy);
            }
        }
        Ok(policies)
    }

    fn build_policy(
        &self,
        ctx: &dyn astersql_expression::BuildContext,
        expression: &ast::ExprNode,
        column: &astersql_meta_model::ColumnInfo,
    ) -> SessionResult<astersql_expression::ExprBox> {
        use astersql_expression::{WithTableInfo, WithDisableConstantFolding};
        let mut column = column.clone();
        column.Offset = 0;
        column.State = astersql_meta_model::SchemaState::Public;
        let table = astersql_meta_model::TableInfo {
            Name: ast::NewCIStr("masking_source"),
            Columns: vec![column],
            ..Default::default()
        };
        astersql_planner_core::PlannerBuildSimpleExpr(
            ctx,
            expression,
            vec![WithTableInfo("", &table), WithDisableConstantFolding()],
        )
        .map_err(|e| SessionError::new(e.to_string()))
    }

    fn mask_value(
        &self,
        expression: &ast::ExprNode,
        column: &astersql_meta_model::ColumnInfo,
        value: Option<&String>,
    ) -> SessionResult<Option<String>> {
        let ctx = astersql_expression_exprstatic::NewExprContext(vec![]);
        let built = self.build_policy(&ctx, expression, column)?;
        let datum = runtime_value_to_datum(value, column, self.session_vars.StmtCtx.TypeFlags())?;
        let mut row = astersql_expression::chunk::mutrow::MutRowFromDatums(vec![datum]);
        row.c.SetNumVirtualRows(1);
        let result = built
            .Eval(ctx.GetEvalCtx(), row.ToRow())
            .map_err(|e| SessionError::new(e.to_string()))?;
        datum_to_runtime_value(&result, Some(column))
    }

    pub(super) fn mask_output(
        &self,
        table: &astersql_meta_model::TableInfo,
        fields: &ast::FieldList,
        rows: &[RelationalRow],
        projected: &mut [Vec<String>],
        indices: &[usize],
        result_fields: &[Option<ConcreteResultField>],
    ) -> SessionResult<()> {
        let policies = self.enabled_policies(table)?;
        if policies.is_empty() {
            return Ok(());
        }
        let mut bound = Vec::new();
        for policy in policies {
            if let Some(col) = table.Columns.iter().find(|c| c.ID == policy.column_id) {
                bound.push((col, self.session_policy(&policy.expression)?));
            }
        }
        let mut expressions = Vec::new();
        for field in &fields.Fields {
            if field.WildCard.is_some() {
                expressions.extend(table.Columns.iter().filter(|c| !c.Hidden).map(|_| None));
            } else {
                expressions.push(field.Expr.as_ref());
            }
        }
        for (index, field) in result_fields.iter().enumerate() {
            let expr = expressions.get(index).copied().flatten();
            let mut dependencies = HashSet::new();
            if let Some(expr) = expr {
                dependencies = references(expr, true);
            } else if let Some(field) = field {
                dependencies.insert(field.column.Name.L.clone());
            }
            let inputs: Vec<_> = bound
                .iter()
                .filter(|(col, _)| dependencies.contains(&col.Name.L))
                .collect();
            if inputs.is_empty() {
                continue;
            }
            if let Some(expr) = expr {
                use ast::Node;
                let mut classification = Reads::default();
                expr.accept(&mut classification);
                if classification.mutable {
                    return Err(SessionError::new(
                        "masking policy cannot be preserved through mutable expression",
                    ));
                }
            }
            for (out, source) in projected.iter_mut().zip(indices) {
                let mut masked = rows[*source].1.clone();
                for (col, policy) in &inputs {
                    let value = self.mask_value(
                        policy,
                        col,
                        masked.get(&col.Name.L).and_then(Option::as_ref),
                    )?;
                    masked.insert(col.Name.L.clone(), value);
                }
                let value = match expr.map(|e| &e.Kind) {
                    Some(ast::ExprKind::Column(c)) => masked.get(&c.Name.L).cloned().flatten(),
                    None => masked.get(&inputs[0].0.Name.L).cloned().flatten(),
                    _ => relational_expression_value(expr.unwrap(), &masked)?,
                };
                out[index] = value.unwrap_or_else(|| SHOW_NULL_CELL.to_owned());
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Reads {
    tables: Vec<ast::TableName>,
    columns: HashSet<String>,
    outputs: HashSet<String>,
    wildcard: bool,
    projections: Vec<Vec<HashSet<String>>>,
    aliases: HashMap<String, HashSet<String>>,
    mutable: bool,
    recursive: bool,
    skip_aggregates: bool,
}

impl Reads {
    fn record_aliases(&mut self, node: &dyn ast::Node, names: &[ast::CIStr]) {
        let Some(stmt) = node.as_any().downcast_ref::<ast::SelectStmt>() else {
            return;
        };
        for (index, field) in stmt.Fields.Fields.iter().enumerate() {
            let alias = names.get(index).unwrap_or(&field.AsName);
            if alias.L.is_empty() {
                continue;
            }
            if let Some(expr) = &field.Expr {
                self.aliases
                    .entry(alias.L.clone())
                    .or_default()
                    .extend(references(expr, true));
            }
        }
    }
    fn expand(&self, names: &HashSet<String>) -> HashSet<String> {
        let mut result = names.clone();
        let mut stack = names.iter().collect::<Vec<_>>();
        while let Some(key) = stack.pop() {
            if let Some(deps) = self.aliases.get(key) {
                for name in deps {
                    if result.insert(name.clone()) {
                        stack.push(name);
                    }
                }
            }
        }
        result
    }
}

impl ast::Visitor for Reads {
    fn enter(&mut self, node: &dyn ast::Node) -> bool {
        if let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>() {
            match &expr.Kind {
                ast::ExprKind::Column(c) => {
                    self.columns.insert(c.Name.L.clone());
                }
                ast::ExprKind::Function { FnName, .. }
                    if astersql_expression::has_mutable_effect(&FnName.L) =>
                {
                    self.mutable = true
                }
                ast::ExprKind::AggregateFunction { .. } | ast::ExprKind::WindowFunction { .. }
                    if self.skip_aggregates =>
                {
                    return true;
                }
                _ => {}
            }
        }
        if let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() {
            let mut fields = vec![];
            for field in &select.Fields.Fields {
                self.wildcard |= field.WildCard.is_some();
                let names = field
                    .Expr
                    .as_ref()
                    .map(|expr| references(expr, false))
                    .unwrap_or_default();
                self.outputs.extend(names.iter().cloned());
                fields.push(
                    field
                        .Expr
                        .as_ref()
                        .map(|e| references(e, true))
                        .unwrap_or_default(),
                );
            }
            self.projections.push(fields);
        }
        false
    }
    fn enter_embedded(&mut self, node: &dyn std::any::Any) -> bool {
        if let Some(cte) = node.downcast_ref::<ast::CommonTableExpression>() {
            self.record_aliases(cte.Query.as_ref(), &cte.ColNameList);
            self.recursive |= cte.IsRecursive;
        }
        if let Some(source) = node.downcast_ref::<ast::TableSource>()
            && let Some(query) = &source.QuerySource
        {
            query.with_node(|query| self.record_aliases(query, &source.ColumnNames));
        }
        false
    }
    fn enter_table_name(&mut self, table: &ast::TableName) -> bool {
        self.tables.push(table.clone());
        false
    }
    fn leave(&mut self, _: &dyn ast::Node) -> bool {
        true
    }
}

fn references(expr: &ast::ExprNode, skip_aggregates: bool) -> HashSet<String> {
    use ast::Node;
    let mut reads = Reads {
        skip_aggregates,
        ..Default::default()
    };
    expr.accept(&mut reads);
    reads.columns
}

struct FoldSession<'a>(&'a ConcreteSession);
impl ast::InPlaceVisitor for FoldSession<'_> {
    fn enter(&mut self, node: &mut dyn ast::Node) -> bool {
        let Some(expr) = node.as_any_mut().downcast_mut::<ast::ExprNode>() else {
            return false;
        };
        if let ast::ExprKind::Column(col) = &mut expr.Kind {
            col.Table = Default::default();
            col.Schema = Default::default();
            return true;
        }
        let ast::ExprKind::Function { FnName, Args, .. } = &expr.Kind else {
            return false;
        };
        if !Args.is_empty() {
            return false;
        }
        let session = self.0;
        let value = match FnName.L.as_str() {
            "current_user" | "user" => format!(
                "{}@{}",
                session.login_user.as_deref().unwrap_or(""),
                session
                    .authenticated_host
                    .as_deref()
                    .or(session.login_host.as_deref())
                    .unwrap_or("%")
            ),
            "current_role" => {
                let mut names = session
                    .active_roles
                    .borrow()
                    .iter()
                    .map(|r| format!("`{}`@`{}`", r.Username, r.Hostname))
                    .collect::<Vec<_>>();
                names.sort();
                if names.is_empty() {
                    "NONE".into()
                } else {
                    names.join(",")
                }
            }
            _ => return false,
        };
        *expr = ast::NewValueExpr(value, "utf8mb4", "utf8mb4_bin");
        true
    }
    fn leave(&mut self, _: &mut dyn ast::Node) -> bool {
        true
    }
}

impl ConcreteSession {
    fn session_policy(&self, sql: &str) -> SessionResult<ast::ExprNode> {
        let mut expr = {
            let mut cache = self.policy_expressions.borrow_mut();
            let version = self.catalog_schema_snapshot().SchemaMetaVersion();
            let mode = &self.state.borrow().sql_mode;
            if cache.version != version || &cache.sql_mode != mode {
                cache.parsed.clear();
                cache.version = version;
                cache.sql_mode.clone_from(mode);
            }
            if let Some(expr) = cache.parsed.get(sql) {
                expr.clone()
            } else {
                let expr = parse_policy(sql)?;
                cache.parsed.insert(sql.into(), expr.clone());
                expr
            }
        };
        ast::Walk(&mut expr, &mut FoldSession(self));
        loop {
            let condition = |e: &ast::ExprNode| -> SessionResult<Option<String>> {
                if !references(e, false).is_empty() {
                    return Err(SessionError::new("nonconstant condition"));
                }
                relational_expression_value(e, &HashMap::new())
            };
            let next = match &expr.Kind {
                ast::ExprKind::Function { FnName, Args, .. }
                    if FnName.L == "if" && Args.len() == 3 =>
                {
                    let Ok(value) = condition(&Args[0]) else {
                        break;
                    };
                    Some(
                        &Args[if relational_truth(value.as_deref()) == Some(true) {
                            1
                        } else {
                            2
                        }],
                    )
                }
                ast::ExprKind::Case {
                    Value,
                    WhenClauses,
                    ElseClause,
                } => {
                    let key = match Value.as_deref().map(condition).transpose() {
                        Ok(key) => key,
                        Err(_) => break,
                    };
                    let mut selected = ElseClause.as_deref();
                    for clause in WhenClauses {
                        let Ok(value) = condition(&clause.Expr) else {
                            return Ok(expr.clone());
                        };
                        if match &key {
                            Some(k) => k.is_some() && k == &value,
                            None => relational_truth(value.as_deref()) == Some(true),
                        } {
                            selected = Some(&clause.Result);
                            break;
                        }
                    }
                    selected
                }
                _ => None,
            };
            let Some(next) = next else { break };
            expr = next.clone();
        }
        Ok(expr)
    }

    pub(super) fn check_masked_reads(&self, node: &dyn ast::Node) -> SessionResult<bool> {
        if self.state.borrow().in_restricted_sql || self.sql_dialect() != ast::SqlDialect::MySQL {
            return Ok(false);
        }
        let any = node.as_any();
        let (op, assignments): (u8, &[ast::Assignment]) =
            if let Some(stmt) = any.downcast_ref::<ast::InsertStmt>() {
                (
                    ast::MaskingPolicyRestrictOpInsertIntoSelect,
                    &stmt.OnDuplicate,
                )
            } else if let Some(stmt) = any.downcast_ref::<ast::UpdateStmt>() {
                (ast::MaskingPolicyRestrictOpUpdateSelect, &stmt.List)
            } else if any.is::<ast::DeleteStmt>() {
                (ast::MaskingPolicyRestrictOpDeleteSelect, &[])
            } else if any
                .downcast_ref::<ast::CreateTableStmt>()
                .is_some_and(|s| s.Select.is_some())
            {
                (ast::MaskingPolicyRestrictOpCTAS, &[])
            } else if any.is::<ast::SelectStmt>() || any.is::<ast::SetOprStmt>() {
                (0, &[])
            } else {
                return Ok(false);
            };
        let mut reads = Reads::default();
        node.accept(&mut reads);
        let mut assigned = HashSet::new();
        for a in assignments {
            if matches!(&a.Expr.Kind,ast::ExprKind::Column(c) if c.Name.L==a.Column.Name.L && c.Table.L==a.Column.Table.L)
            {
                continue;
            }
            assigned.extend(references(&a.Expr, false));
        }
        let mut redact = false;
        for name in &reads.tables {
            let db = if name.Schema.L.is_empty() {
                self.current_database()
            } else {
                name.Schema.L.clone()
            };
            if matches!(
                db.as_str(),
                "mysql" | "information_schema" | "performance_schema" | "metrics_schema"
            ) {
                continue;
            }
            let Some(table) =
                self.snapshot_table(&self.catalog_schema_snapshot(), &db, &name.Name.L)
            else {
                continue;
            };
            for policy in self.enabled_policies(&table)? {
                let Some(col) = table.Columns.iter().find(|c| c.ID == policy.column_id) else {
                    continue;
                };
                let key = &col.Name.L;
                if !reads.wildcard
                    && !reads.columns.contains(key)
                    && !reads.outputs.contains(key)
                    && !assigned.contains(key)
                {
                    continue;
                }
                let expr = self.session_policy(&policy.expression)?;
                if matches!(&expr.Kind,ast::ExprKind::Column(c) if &c.Name.L==key) {
                    continue;
                }
                redact = true;
                let mut ops = if reads.wildcard || reads.outputs.contains(key) {
                    op
                } else {
                    0
                };
                if assigned.contains(key) {
                    ops |= ast::MaskingPolicyRestrictOpUpdateSelect;
                }
                if policy.restrict_ops.0 & ops != 0 {
                    return Err(SessionError::new(
                        astersql_util_dbterror_plannererrors::ErrAccessDeniedToMaskedColumn
                            .GenWithStackByArgs(&[col.Name.O.clone().into()])
                            .to_string(),
                    ));
                }
            }
        }
        Ok(redact)
    }

    pub(super) fn redact_masked_result<T>(&self, result: SessionResult<T>) -> SessionResult<T> {
        result.map_err(|err| {
            let Some((prefix, text)) = err.message.split_once(']') else {
                return SessionError::new(HIDDEN);
            };
            let Some(code) = prefix
                .rsplit_once(':')
                .and_then(|(_, code)| code.parse::<u16>().ok())
            else {
                return SessionError::new(HIDDEN);
            };
            SessionError::new(format!("{prefix}]{}", masked_diagnostic(code, text)))
        })
    }
}

const HIDDEN: &str =
    "the error message is hidden because the statement reads a column masked by a masking policy";
pub(super) fn masked_diagnostic(code: u16, text: &str) -> String {
    use astersql_errno::{errcode::*, errname::MySQLErrName};
    static VERB: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"%[-+# 0]*\d*(?:\.\d+)?[a-zA-Z]").unwrap());
    if matches!(
        code,
        ErrDBaccessDenied
            | ErrTableaccessDenied
            | ErrColumnaccessDenied
            | ErrSpecificAccessDenied
            | ErrAccessDeniedToMaskedColumn
            | ErrBadDB
            | ErrNoSuchTable
            | ErrBadField
            | ErrBadNull
            | ErrDataTooLong
    ) {
        return text.into();
    }
    if code == ErrUnknown {
        return HIDDEN.into();
    }
    let mark = if text.ends_with("[try again later]") {
        " [try again later]"
    } else {
        ""
    };
    let alias = if code == ErrTruncatedWrongValue {
        Some(ErrWrongValue)
    } else {
        None
    };
    for c in std::iter::once(code).chain(alias) {
        let Some(msg) = MySQLErrName.get(&c) else {
            continue;
        };
        let first = match c {
            ErrWrongValueForType | ErrInvalidJSONData => 1,
            ErrInvalidJSONTextInParam | ErrInvalidJSONType => 2,
            ErrRegexp
            | ErrUnknownTimeZone
            | ErrWrongStringLength
            | ErrUnknownLocale
            | ErrCannotConvertString
            | ErrInvalidWeekModeFormat
            | ErrLazyUniquenessCheckFailure
            | ErrUserLockWrongName
            | ErrTimeStampInDSTTransition
            | ErrTooBigPrecision => 0,
            _ => msg.RedactArgPos.iter().copied().min().unwrap_or(0),
        };
        let mut rest = text;
        let mut last = 0;
        for (i, m) in VERB.find_iter(&msg.Raw).enumerate() {
            let literal = &msg.Raw[last..m.start()];
            if i == 0 {
                let Some(tail) = rest.strip_prefix(literal) else {
                    break;
                };
                rest = tail;
            } else {
                if literal.is_empty() {
                    break;
                }
                let Some((_, tail)) = rest.split_once(literal) else {
                    break;
                };
                rest = tail;
            }
            if i == first {
                return format!(
                    "{}{}{mark}",
                    &text[..text.len() - rest.len()],
                    VERB.replace_all(&msg.Raw[m.start()..], "?")
                );
            }
            last = m.end();
        }
    }
    let message = MySQLErrName
        .get(&code)
        .map(|msg| VERB.replace_all(&msg.Raw, "?").into_owned())
        .unwrap_or_else(|| HIDDEN.into());
    format!("{message}{mark}")
}

impl ConcreteSession {
    fn validate_policy_expression(
        &self,
        expr: &ast::ExprNode,
        column: &astersql_meta_model::ColumnInfo,
    ) -> SessionResult<()> {
        if references(expr, false).iter().any(|n| n != &column.Name.L) {
            return Err(SessionError::new(format!(
                "[ddl:8275]Masking policy expression must only reference column '{}'",
                column.Name.O
            )));
        }
        let mut expr = expr.clone();
        ast::Walk(&mut expr, &mut FoldSession(self));
        let ctx = astersql_expression_exprstatic::NewExprContext(vec![]);
        self.build_policy(&ctx, &expr, column)?;
        Ok(())
    }

    // For joins and derived relations, bind by origin before considering display
    // names. Never expose a computed result when its protected input was lost.
    pub(super) fn mask_query_result(
        &self,
        node: &dyn ast::Node,
        result: &mut ConcreteRecordSet,
        inputs: &ProjectionInputs,
        outputs: &[Values],
    ) -> SessionResult<()> {
        if self.sql_dialect() != ast::SqlDialect::MySQL || self.state.borrow().in_restricted_sql {
            return Ok(());
        }
        let mut reads = Reads::default();
        node.accept(&mut reads);
        let mut bound = vec![];
        let mut seen = HashSet::new();
        for name in &reads.tables {
            let db = if name.Schema.L.is_empty() {
                self.current_database()
            } else {
                name.Schema.L.clone()
            };
            let Some(table) =
                self.snapshot_table(&self.catalog_schema_snapshot(), &db, &name.Name.L)
            else {
                continue;
            };
            if !seen.insert(table.ID) {
                continue;
            }
            for p in self.enabled_policies(&table)? {
                if let Some(col) = table.Columns.iter().find(|c| c.ID == p.column_id) {
                    let expr = self.session_policy(&p.expression)?;
                    if !matches!(&expr.Kind,ast::ExprKind::Column(c) if c.Name.L==col.Name.L) {
                        bound.push((table.ID, col.clone(), expr));
                    }
                }
            }
        }
        if bound.is_empty() {
            return Ok(());
        }
        if reads.recursive
            && (reads.wildcard
                || bound
                    .iter()
                    .any(|(_, col, _)| reads.outputs.contains(&col.Name.L)))
        {
            return Err(SessionError::new(
                "masking policy cannot be preserved through recursive CTE",
            ));
        }
        // Set operations discard each row's branch identity. Only a direct
        // projection of the same physical policy column survives every branch.
        if let Some(union) = node.as_any().downcast_ref::<ast::SetOprStmt>() {
            let mismatch = || SessionError::new("masking policy cannot be preserved through UNION");
            let mut pending = vec![&union.select_list];
            let mut common = None;
            while let Some(list) = pending.pop() {
                for branch in &list.selects {
                    if let Some(nested) = branch.as_any().downcast_ref::<ast::SetOprSelectList>() {
                        pending.push(nested);
                        continue;
                    }
                    if let Some(nested) = branch.as_any().downcast_ref::<ast::SetOprStmt>() {
                        pending.push(&nested.select_list);
                        continue;
                    }
                    let fields = self.relational_query_node_result_fields(branch.as_ref(), &[])?;
                    if fields.len() != result.result_fields.len() {
                        return Err(mismatch());
                    }
                    let mut branch_reads = Reads::default();
                    branch.accept(&mut branch_reads);
                    let mut policies = Vec::with_capacity(fields.len());
                    for (idx, field) in fields.iter().enumerate() {
                        let policy = field.column_origin.as_ref().and_then(|origin| {
                            bound.iter().position(|(id, col, _)| {
                                *id == origin.table_id && col.ID == field.column.ID
                            })
                        });
                        if field.column_origin.is_none() {
                            let names = branch_reads
                                .projections
                                .first()
                                .and_then(|p| p.get(idx))
                                .map(|names| reads.expand(names))
                                .unwrap_or_default();
                            if bound.iter().any(|(_, col, _)| {
                                names.contains(&col.Name.L)
                                    || branch_reads.wildcard && field.column.Name.L == col.Name.L
                            }) {
                                return Err(mismatch());
                            }
                        }
                        policies.push(policy);
                    }
                    if common.as_ref().is_some_and(|prev| prev != &policies) {
                        return Err(mismatch());
                    }
                    common = Some(policies);
                }
            }
            for (index, policy) in common.ok_or_else(mismatch)?.into_iter().enumerate() {
                let Some(policy) = policy else { continue };
                let (_, col, expr) = &bound[policy];
                for row in &mut result.rows {
                    let value = row.get(index).filter(|v| v.as_str() != SHOW_NULL_CELL);
                    row[index] = self
                        .mask_value(expr, col, value)?
                        .unwrap_or_else(|| SHOW_NULL_CELL.to_owned());
                }
            }
            return Ok(());
        }
        for (index, field) in result.result_fields.iter().enumerate() {
            let origin = field.as_ref().and_then(|f| f.column_origin.as_ref());
            let output_deps = reads
                .projections
                .first()
                .and_then(|fields| fields.get(index))
                .map(|columns| reads.expand(columns))
                .unwrap_or_default();
            let projected = bound
                .iter()
                .any(|(_, col, _)| output_deps.contains(&col.Name.L));
            if projected
                && let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>()
                && let Some(expr) = select
                    .Fields
                    .Fields
                    .get(index)
                    .and_then(|field| field.Expr.as_ref())
                && !matches!(expr.Kind, ast::ExprKind::Column(_))
            {
                let deps = reads.expand(&references(expr, true));
                if reads.mutable {
                    return Err(SessionError::new(
                        "masking policy cannot be preserved through mutable expression",
                    ));
                }
                let sources = self.relational_select_source_fields(select)?;
                for (out, raw) in result.rows.iter_mut().zip(outputs) {
                    let mut values = inputs
                        .source(raw)
                        .ok_or_else(|| {
                            SessionError::new(
                                "masking policy cannot be preserved through projection",
                            )
                        })?
                        .clone();
                    let mut substituted = false;
                    for (id, col, policy) in &bound {
                        if !deps.contains(&col.Name.L) {
                            continue;
                        }
                        for source in sources.iter().filter(|f| {
                            f.column_origin.as_ref().is_some_and(|o| o.table_id == *id)
                                && f.column.ID == col.ID
                        }) {
                            let key =
                                format!("{}.{}", source.table_as_name.L, source.column_as_name.L);
                            let input = values
                                .get(&key)
                                .or_else(|| values.get(&source.column_as_name.L))
                                .ok_or_else(|| {
                                    SessionError::new("masking policy source missing")
                                })?;
                            let masked = self.mask_value(policy, col, input.as_ref())?;
                            substituted = true;
                            values.insert(key, masked.clone());
                            values.insert(source.column_as_name.L.clone(), masked);
                        }
                    }
                    if !substituted {
                        return Err(SessionError::new(
                            "masking policy cannot be preserved through projection",
                        ));
                    }
                    out[index] = self
                        .relational_query_expression_value(expr, &values, None)?
                        .unwrap_or_else(|| SHOW_NULL_CELL.to_owned());
                }
                continue;
            }
            let candidates = bound
                .iter()
                .filter(|(id, col, _)| {
                    if let Some(origin) = origin {
                        return *id == origin.table_id
                            && field.as_ref().is_some_and(|f| f.column.ID == col.ID);
                    }
                    output_deps.contains(&col.Name.L)
                        || reads.wildcard
                            && field.as_ref().is_some_and(|f| {
                                reads
                                    .expand(&HashSet::from([f.column.Name.L.clone()]))
                                    .contains(&col.Name.L)
                            })
                })
                .collect::<Vec<_>>();
            if candidates.is_empty() && origin.is_some() {
                continue;
            }
            if candidates.is_empty() && !projected {
                continue;
            }
            let [(_, col, expr)] = candidates.as_slice() else {
                return Err(SessionError::new(
                    "masking policy cannot be preserved through projection",
                ));
            };
            for row in &mut result.rows {
                let value = row.get(index).filter(|v| v.as_str() != SHOW_NULL_CELL);
                row[index] = self
                    .mask_value(expr, col, value)?
                    .unwrap_or_else(|| SHOW_NULL_CELL.to_owned());
            }
        }
        Ok(())
    }
}

impl ConcreteSession {
    pub(super) fn check_masked_shard(
        &self,
        stmt: &ast::NonTransactionalDMLStmt,
    ) -> SessionResult<()> {
        let Some(dml) = stmt.DMLStmt.as_deref() else {
            return Ok(());
        };
        let mut reads = Reads::default();
        dml.accept(&mut reads);
        let shard = &stmt.ShardColumn;
        for source in reads.tables {
            if !shard.Table.L.is_empty() && source.Name.L != shard.Table.L {
                continue;
            }
            let db = if source.Schema.L.is_empty() {
                self.current_database()
            } else {
                source.Schema.L.clone()
            };
            if !shard.Schema.L.is_empty() && shard.Schema.L != db {
                continue;
            }
            let Some(table) =
                self.snapshot_table(&self.catalog_schema_snapshot(), &db, &source.Name.L)
            else {
                continue;
            };
            let col = if !shard.Name.L.is_empty() {
                table.Columns.iter().find(|c| c.Name.L == shard.Name.L)
            } else if table.PKIsHandle || table.IsCommonHandle {
                table
                    .Columns
                    .iter()
                    .find(|c| astersql_parser_mysql::r#type::HasPriKeyFlag(c.GetFlag()))
            } else {
                None
            };
            let Some(col) = col else { return Ok(()) };
            if let Some(user) = self.login_user.as_deref() {
                let host = self
                    .authenticated_host
                    .as_deref()
                    .or(self.login_host.as_deref())
                    .unwrap_or("%");
                if !runtime_privilege_handle(&self.domain)
                    .Get()
                    .RequestVerification(
                        &self.active_roles.borrow(),
                        user,
                        host,
                        &db,
                        &source.Name.L,
                        &col.Name.L,
                        astersql_privilege_privileges::SelectPriv,
                    )
                {
                    return Ok(());
                }
            }
            for policy in self.enabled_policies(&table)? {
                if policy.column_id == col.ID
                    && !matches!(self.session_policy(&policy.expression)?.Kind,ast::ExprKind::Column(c) if c.Name.L==col.Name.L)
                {
                    return Err(SessionError::new(format!(
                        "Non-transactional DML, shard column {} is masked for the current user by a masking policy. Please specify another shard column",
                        col.Name.L
                    )));
                }
            }
            break;
        }
        Ok(())
    }
}
