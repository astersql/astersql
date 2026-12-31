// Copyright 2026 AsterSQL.
//! PG-only DataGrip catalog probes backed by canonical schema/transaction data.
use crate::conn::{
    CancellationToken, ColumnInfo, ConnError, ConnResult, NativeType, PreparedMetadata,
    QueryResult, TiDBContext, Value,
};

// Fixed provider slots preserve the existing catalog column layout. Joined
// relations get separate slots, including empty providers after LEFT JOIN.
// Includes constraint state and auxiliary identities; every JOIN uses this stride.
const CATALOG_ROW_WIDTH: usize = 46;
const STANDARD_COLUMN_MODEL_SLOT: usize = 44;
const STANDARD_COLUMN_ID_SLOT: usize = 45;
const SCHEMATA_COLUMNS: &[&str] = &[
    "catalog_name",
    "schema_name",
    "schema_owner",
    "default_character_set_catalog",
    "default_character_set_schema",
    "default_character_set_name",
    "sql_path",
];
const TABLES_COLUMNS: &[&str] = &[
    "table_catalog",
    "table_schema",
    "table_name",
    "table_type",
    "self_referencing_column_name",
    "reference_generation",
    "user_defined_type_catalog",
    "user_defined_type_schema",
    "user_defined_type_name",
    "is_insertable_into",
    "is_typed",
    "commit_action",
];
const CONSTRAINT_COLUMN_USAGE_COLUMNS: &[&str] = &[
    "table_catalog",
    "table_schema",
    "table_name",
    "column_name",
    "constraint_catalog",
    "constraint_schema",
    "constraint_name",
];
const REFERENTIAL_CONSTRAINTS_COLUMNS: &[&str] = &[
    "constraint_catalog",
    "constraint_schema",
    "constraint_name",
    "unique_constraint_catalog",
    "unique_constraint_schema",
    "unique_constraint_name",
    "match_option",
    "update_rule",
    "delete_rule",
];
const KEY_COLUMN_USAGE_COLUMNS: &[&str] = &[
    "constraint_catalog",
    "constraint_schema",
    "constraint_name",
    "table_catalog",
    "table_schema",
    "table_name",
    "column_name",
    "ordinal_position",
    "position_in_unique_constraint",
];
const TABLE_CONSTRAINTS_COLUMNS: &[&str] = &[
    "constraint_catalog",
    "constraint_schema",
    "constraint_name",
    "table_catalog",
    "table_schema",
    "table_name",
    "constraint_type",
    "is_deferrable",
    "initially_deferred",
    "enforced",
    "nulls_distinct",
];
const VIEWS_COLUMNS: &[&str] = &[
    "table_catalog",
    "table_schema",
    "table_name",
    "view_definition",
    "check_option",
    "is_updatable",
    "is_insertable_into",
    "is_trigger_updatable",
    "is_trigger_deletable",
    "is_trigger_insertable_into",
];
// Preserve PostgreSQL attribute numbers even while later column families remain gated.
const STANDARD_COLUMNS: &[(&str, usize)] = &[
    ("table_catalog", 0),
    ("table_schema", 1),
    ("table_name", 2),
    ("column_name", 3),
    ("ordinal_position", 4),
    ("column_default", 5),
    ("is_nullable", 6),
    ("data_type", 7),
    ("character_maximum_length", 8),
    ("character_octet_length", 9),
    ("numeric_precision", 10),
    ("numeric_precision_radix", 11),
    ("numeric_scale", 12),
    ("datetime_precision", 13),
    ("interval_type", 14),
    ("interval_precision", 15),
    ("character_set_catalog", 16),
    ("character_set_schema", 17),
    ("character_set_name", 18),
    ("collation_catalog", 19),
    ("collation_schema", 20),
    ("collation_name", 21),
    ("domain_catalog", 22),
    ("domain_schema", 23),
    ("domain_name", 24),
    ("udt_catalog", 25),
    ("udt_schema", 26),
    ("udt_name", 27),
    ("scope_catalog", 28),
    ("scope_schema", 29),
    ("scope_name", 30),
    ("maximum_cardinality", 31),
    ("dtd_identifier", 32),
    ("is_self_referencing", 33),
    ("is_identity", 34),
    ("identity_generation", 35),
    ("identity_start", 36),
    ("identity_increment", 37),
    ("identity_maximum", 38),
    ("identity_minimum", 39),
    ("identity_cycle", 40),
    ("is_generated", 41),
    ("generation_expression", 42),
    ("is_updatable", 43),
];
fn standard_column_type(slot: usize) -> u8 {
    match slot {
        4 | 8..=13 | 15 | 31 => 3,
        6 | 33 | 34 | 40 | 43 => crate::pg_result::CatalogColumnType::YesOrNo as u8,
        5 | 7 | 14 | 35..=39 | 41 | 42 => crate::pg_result::CatalogColumnType::Varchar as u8,
        _ => crate::pg_result::CatalogColumnType::Name as u8,
    }
}
fn tables_identifier(slot: usize) -> bool {
    matches!(slot, 0 | 1 | 2 | 4 | 6 | 7 | 8)
}
// Private transport code for the (int2, int4) expansion record.
const EXPANDED_INDEX_KEY: u8 = 220;
// Preserve the existing public CTE projection bound independently of provider slots.
const MAX_CATALOG_CTE_COLUMNS: usize = 24;
const MAX_CATALOG_ROWS: usize = 16_384;
const MAX_CATALOG_JOIN_WORK: usize = 100_000;
const MAX_CATALOG_AGGREGATE_BYTES: usize = 1024 * 1024;
const CLASS_RELTUPLES: usize = 26;
const CLASS_INDEX_TABLE_ID: usize = 27;
const CLASS_INDEX_ID: usize = 28;
const CLASS_RELPAGES: usize = 29;
const CLASS_RELOPTIONS: usize = 30;
const CLASS_RELOPTIONS_KNOWN: usize = 31;
#[derive(Clone, Debug, PartialEq, Eq)]
struct MaterializedColumn {
    name: String,
    code: u8,
    flags: usize,
    catalog_origin: Option<(u32, i16)>,
}
type CteColumns = std::collections::HashMap<usize, Vec<MaterializedColumn>>;
type CatalogRows = std::sync::Arc<Vec<Vec<Value>>>;
type FunctionPrivilegeFacts = Vec<(String, String, astersql_session::runtime::PgDatabaseFact)>;

// Shared across every CTE and subquery in one Execute. Provider rows, native
// identity resolution and regclass conversions all use this single snapshot.
struct TablePrivilegeSnapshot {
    models: Vec<(String, String, astersql_meta_model::TableInfo)>,
    namespaces: Vec<astersql_session::runtime::PgNamespaceFact>,
}

struct Execution<'a> {
    context: &'a dyn TiDBContext,
    cancel: &'a CancellationToken,
    snapshot: Option<astersql_infoschema::SchemaRef>,
    database: String,
    database_facts: std::cell::RefCell<Option<Vec<astersql_session::runtime::PgDatabaseFact>>>,
    database_role_names: std::cell::RefCell<std::collections::BTreeMap<i64, String>>,
    table_privileges: std::cell::RefCell<Option<TablePrivilegeSnapshot>>,
    role_facts: std::cell::RefCell<Option<Vec<astersql_session::runtime::PgRoleFact>>>,
    type_namespaces: std::cell::RefCell<Option<Vec<astersql_session::runtime::PgNamespaceFact>>>,
    function_privileges: std::cell::RefCell<Option<FunctionPrivilegeFacts>>,
    session_identity: std::cell::RefCell<Option<(String, String)>>,
    pg_xid: std::cell::Cell<Option<u32>>,
    pg_age_reference: std::cell::Cell<Option<u32>>,
    providers: std::cell::RefCell<std::collections::HashMap<String, CatalogRows>>,
    index_entry_counts:
        std::cell::RefCell<std::collections::HashMap<i64, std::collections::BTreeMap<i64, u64>>>,
    ctes: std::cell::RefCell<std::collections::HashMap<usize, CatalogRows>>,
    materialized: std::cell::Cell<usize>,
    work: std::cell::Cell<usize>,
    regex: astersql_expression::RegexpEngine,
    regex_patterns: std::cell::RefCell<std::collections::HashMap<String, u64>>,
}
impl Execution<'_> {
    fn regex_match(&self, value: &str, pattern: String) -> ConnResult<bool> {
        if pattern.len() > 1024 {
            return Err(database_identity_unavailable(
                "catalog regex pattern is too long",
            ));
        }
        // Support the portable literal, grouping, alternation, wildcard and
        // anchor subset of PG's default ARE mode. Do not reinterpret PG-specific
        // escapes, character classes, or embedded flags with native semantics.
        let mut escaped = false;
        for ch in pattern.chars() {
            if escaped {
                if !r"\.^$*+?()[]{}|".contains(ch) {
                    return Err(database_identity_unavailable(
                        "unsupported catalog regex escape",
                    ));
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if matches!(ch, '[' | ']' | '{' | '}' | '?' | '+') {
                return Err(database_identity_unavailable(
                    "unsupported catalog regex syntax",
                ));
            }
        }
        if pattern.is_empty() {
            return Ok(true);
        }
        let mut patterns = self.regex_patterns.borrow_mut();
        let id = patterns.len() as u64;
        if id >= 128 && !patterns.contains_key(&pattern) {
            return Err(database_identity_unavailable(
                "too many catalog regex patterns",
            ));
        }
        let id = *patterns.entry(pattern.clone()).or_insert(id);
        self.regex
            .regexp_like_cached(id, value, &pattern, "cs", true)
            .map(|matched| matched != 0)
            .map_err(|error| {
                ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                    state: "2201B",
                    message: error.to_string(),
                    detail: None,
                    hint: None,
                    position: None,
                })
            })
    }

    fn type_namespaces(
        &self,
    ) -> ConnResult<std::cell::Ref<'_, [astersql_session::runtime::PgNamespaceFact]>> {
        if self.type_namespaces.borrow().is_none() {
            *self.type_namespaces.borrow_mut() = Some(
                self.context
                    .pg_namespace_facts()
                    .transpose()?
                    .unwrap_or_default(),
            );
        }
        Ok(std::cell::Ref::map(
            self.type_namespaces.borrow(),
            |facts| facts.as_deref().unwrap(),
        ))
    }

    fn function_privileges(&self) -> ConnResult<std::cell::Ref<'_, FunctionPrivilegeFacts>> {
        if self.function_privileges.borrow().is_none() {
            let facts = astersql_session::runtime::pg_function_facts(
                &self.type_namespaces()?,
                &self.role_facts()?,
            );
            *self.function_privileges.borrow_mut() = Some(facts);
        }
        Ok(std::cell::Ref::map(
            self.function_privileges.borrow(),
            |facts| facts.as_ref().unwrap(),
        ))
    }

    fn table_privileges(&self) -> ConnResult<std::cell::Ref<'_, TablePrivilegeSnapshot>> {
        if self.table_privileges.borrow().is_none() {
            let snapshot = self
                .snapshot
                .as_deref()
                .ok_or_else(|| database_identity_unavailable("relation snapshot unavailable"))?;
            *self.table_privileges.borrow_mut() = Some(table_privilege_models(
                self.context,
                snapshot,
                &self.database,
            )?);
        }
        Ok(std::cell::Ref::map(
            self.table_privileges.borrow(),
            |facts| facts.as_ref().unwrap(),
        ))
    }
    fn session_identity(&self) -> ConnResult<(String, String)> {
        if self.session_identity.borrow().is_none() {
            *self.session_identity.borrow_mut() = Some(self.context.pg_session_identity()?);
        }
        Ok(self.session_identity.borrow().as_ref().unwrap().clone())
    }
    fn role_facts(&self) -> ConnResult<Vec<astersql_session::runtime::PgRoleFact>> {
        if self.role_facts.borrow().is_none() {
            *self.role_facts.borrow_mut() = Some(self.context.pg_role_facts()?);
        }
        Ok(self.role_facts.borrow().as_ref().unwrap().clone())
    }
    fn database_facts(&self) -> ConnResult<Vec<astersql_session::runtime::PgDatabaseFact>> {
        if self.database_facts.borrow().is_none() {
            let facts = self.context.pg_database_facts(None)?;
            *self.database_role_names.borrow_mut() = facts
                .first()
                .map_or_else(Default::default, |f| (*f.roles).clone());
            *self.database_facts.borrow_mut() = Some(facts);
        }
        Ok(self.database_facts.borrow().as_ref().unwrap().clone())
    }
    fn database_role_name(&self, oid: i64) -> ConnResult<Value> {
        if self.database_facts.borrow().is_none() {
            self.database_facts()?;
        }
        Ok(self
            .database_role_names
            .borrow()
            .get(&oid)
            .cloned()
            .map_or(Value::Null, Value::Text))
    }
    fn role_name(&self, oid: i64) -> ConnResult<Value> {
        // Use public stable role identities, independently of database ownership
        // and the caller's effective role. Unknown OIDs follow PostgreSQL nameout.
        Ok(Value::Text(
            self.role_facts()?
                .into_iter()
                .find(|role| role.oid == oid)
                .map_or_else(|| format!("unknown (OID={oid})"), |role| role.name),
        ))
    }
    fn comparison(&self) -> ConnResult<()> {
        self.charge_work(1)
    }
    fn charge_work(&self, count: usize) -> ConnResult<()> {
        check_catalog_cancel(self.cancel)?;
        let work = self.work.get() + count;
        if work > MAX_CATALOG_JOIN_WORK {
            return Err(catalog_work_limit());
        }
        self.work.set(work);
        Ok(())
    }
    fn materialize(&self, rows: Vec<Vec<Value>>) -> ConnResult<CatalogRows> {
        check_catalog_cancel(self.cancel)?;
        self.materialized.set(self.materialized.get() + rows.len());
        if self.materialized.get() > MAX_CATALOG_ROWS {
            return Err(catalog_row_limit());
        }
        Ok(std::sync::Arc::new(rows))
    }
}
fn database_identity_unavailable(message: &str) -> ConnError {
    ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
        state: "0A000",
        message: message.into(),
        detail: None,
        hint: None,
        position: None,
    })
}
fn catalog_row_limit() -> ConnError {
    ConnError::Session("PG catalog row limit exceeded (16384 rows)".into())
}
fn catalog_work_limit() -> ConnError {
    ConnError::Session("PG catalog join work limit exceeded (100000 comparisons)".into())
}
fn check_catalog_cancel(cancel: &CancellationToken) -> ConnResult<()> {
    if cancel.is_cancelled() {
        Err(ConnError::Session("Query execution was interrupted".into()))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogTraversalBarrierStage {
    /// Inside `class_rows_with_cancel` while traversing real database relation
    /// models before the `pg_class` scan finishes.
    ProviderScan,
    /// Inside `CatalogQuery::execute_rows` while traversing a real JOIN loop.
    JoinTraversal,
    /// Inside `CatalogQuery::project` while traversing rows for WHERE/projection.
    FilterProjection,
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct CatalogTraversalBarrierEvent {
    pub(crate) database: String,
    pub(crate) stage: CatalogTraversalBarrierStage,
    pub(crate) detail: String,
    pub(crate) rows_seen: usize,
    pub(crate) cancel_token_addr: usize,
}

#[cfg(test)]
struct CatalogTraversalBarrierState {
    target_database: Option<String>,
    stage: CatalogTraversalBarrierStage,
    target_detail: Option<String>,
    min_rows_seen: usize,
    wake_on_cancel: bool,
    entered: std::sync::mpsc::SyncSender<CatalogTraversalBarrierEvent>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static CATALOG_TRAVERSAL_BARRIER: std::sync::Mutex<Option<CatalogTraversalBarrierState>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct CatalogTraversalBarrierGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for CatalogTraversalBarrierGuard {
    fn drop(&mut self) {
        let mut slot = CATALOG_TRAVERSAL_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
}

/// Install a deterministic one-shot traversal barrier inside `pg_catalog`
/// execution. When `wake_on_cancel` is true, the barrier wakes strictly from
/// `catalog_cancel` (`cancel.is_cancelled()`), proving independent token
/// propagation without depending on `SQLKiller`.
#[cfg(test)]
pub(crate) fn install_catalog_traversal_barrier(
    target_database: Option<&str>,
    stage: CatalogTraversalBarrierStage,
    target_detail: Option<&str>,
    min_rows_seen: usize,
    wake_on_cancel: bool,
) -> (
    CatalogTraversalBarrierGuard,
    std::sync::mpsc::Receiver<CatalogTraversalBarrierEvent>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let mut slot = CATALOG_TRAVERSAL_BARRIER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(CatalogTraversalBarrierState {
        target_database: target_database.map(str::to_owned),
        stage,
        target_detail: target_detail.map(str::to_owned),
        min_rows_seen,
        wake_on_cancel,
        entered: entered_tx,
        release: release_rx,
    });
    (
        CatalogTraversalBarrierGuard { _private: () },
        entered_rx,
        release_tx,
    )
}

#[cfg(test)]
fn maybe_pause_catalog_traversal_barrier(
    database: &str,
    stage: CatalogTraversalBarrierStage,
    detail: &str,
    rows_seen: usize,
    cancel: &CancellationToken,
) {
    let pending = {
        let mut slot = CATALOG_TRAVERSAL_BARRIER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = slot.as_ref().is_some_and(|state| {
            state.stage == stage
                && state
                    .target_database
                    .as_ref()
                    .is_none_or(|expected| expected == database)
                && state
                    .target_detail
                    .as_ref()
                    .is_none_or(|expected| expected == detail)
                && rows_seen >= state.min_rows_seen
        });
        if matches { slot.take() } else { None }
    };
    if let Some(state) = pending {
        let event = CatalogTraversalBarrierEvent {
            database: database.to_owned(),
            stage,
            detail: detail.to_owned(),
            rows_seen,
            cancel_token_addr: cancel as *const CancellationToken as usize,
        };
        let _ = state.entered.send(event);
        loop {
            if state.wake_on_cancel && cancel.is_cancelled() {
                break;
            }
            match state
                .release
                .recv_timeout(std::time::Duration::from_millis(5))
            {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

pub(crate) const DATABASES_SQL: &str = r#"select N.oid::bigint as id,
       datname as name, D.description, datistemplate as is_template,
       datallowconn as allow_connections,
       pg_catalog.pg_get_userbyid(N.datdba) as "owner"
from pg_catalog.pg_database N
left join pg_catalog.pg_shdescription D on N.oid = D.objoid
order by case when datname = pg_catalog.current_database() then -1::bigint else N.oid::bigint end"#;
pub(crate) const TRANSACTIONS_SQL: &str = "select L.transactionid::varchar::bigint as transaction_id from pg_catalog.pg_locks L where L.transactionid is not null order by pg_catalog.age(L.transactionid) desc limit 1";

use crate::pg_catalog_query::{self, CastType, Expr, ParseResult, Select};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogQuery {
    pub(crate) select: Select,
    pub(crate) current_schema: Option<String>,
    pub(crate) public_first: bool,
    relation_path: Vec<String>,
    cte_columns: CteColumns,
    parameter_oids: Vec<u32>,
    parameter_values: Vec<Expr>,
    standard_view_id: Option<[i64; 8]>,
}
impl CatalogQuery {
    pub(crate) fn parse(sql: &str) -> ParseResult<Option<Self>> {
        let Some(select) = pg_catalog_query::parse(sql)? else {
            return Ok(None);
        };
        let mut query = Self {
            select,
            current_schema: Some("public".into()),
            public_first: false,
            relation_path: vec!["pg_catalog".into(), "public".into()],
            cte_columns: CteColumns::new(),
            parameter_oids: Vec::new(),
            parameter_values: Vec::new(),
            standard_view_id: None,
        };
        query.parameters(&[])?;
        query.bind()?;
        Ok(Some(query))
    }
    pub(crate) fn parse_session(
        sql: &str,
        context: &dyn TiDBContext,
        session: &crate::pg_session::PgSession,
    ) -> ParseResult<Option<Self>> {
        let query = Self::parse_session_with_types(sql, context, session, &[])?;
        if query
            .as_ref()
            .is_some_and(|query| !query.parameter_oids.is_empty())
        {
            return Err(("42P02", "catalog parameters require Parse and Bind".into()));
        }
        Ok(query)
    }
    pub(crate) fn parse_session_with_types(
        sql: &str,
        context: &dyn TiDBContext,
        session: &crate::pg_session::PgSession,
        oids: &[u32],
    ) -> ParseResult<Option<Self>> {
        let names = pg_catalog_query::implicit_relations(sql);
        // Delay catalog diagnostics until shared binding has identified real
        // ordinary relations, even when every catalog name is qualified.
        if names.is_empty() && matches!(pg_catalog_query::parse(sql), Ok(None)) {
            return Ok(None);
        }
        let mut shadowed = Vec::new();
        let path = session
            .effective_explicit_path(context)
            .map_err(|e| (crate::pg_conn::sqlstate(&e), e.to_string()))?;
        let public_first = path
            .iter()
            .position(|s| s == "public")
            .zip(path.iter().position(|s| s == "pg_catalog"))
            .is_some_and(|(public, catalog)| public < catalog);
        // Only namespaces explicitly before pg_catalog can shadow it. If it
        // was omitted, PostgreSQL searches the implicit catalog first.
        if let Some(catalog) = path.iter().position(|name| name == "pg_catalog") {
            for schema in &path[..catalog] {
                for name in &names {
                    if let Some(bound) =
                        context.pg_bind_relation(Some(schema.clone()), name.clone(), false)
                    {
                        match bound {
                            Ok(_) => shadowed.push(name.clone()),
                            Err(error) if crate::pg_conn::sqlstate(&error) == "42P01" => {}
                            Err(error) => {
                                return Err((crate::pg_conn::sqlstate(&error), error.to_string()));
                            }
                        }
                    }
                }
            }
        }
        if public_first && !names.is_empty() {
            let current = context
                .execute_query("SELECT DATABASE()", false, &CancellationToken::new())
                .map_err(|e| (crate::pg_conn::sqlstate(&e), e.to_string()))?;
            if let Some(Value::Text(database)) = current
                .first()
                .and_then(|r| r.rows.first())
                .and_then(|r| r.first())
            {
                let snapshot = context
                    .schema_snapshot()
                    .ok_or_else(|| ("0A000", "schema snapshot is unavailable".into()))?;
                let tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ("0A000", e.to_string()))?;
                shadowed.extend(
                    tables
                        .iter()
                        .filter(|t| names.contains(&t.name.original))
                        .map(|t| t.name.original.clone()),
                );
            }
        }
        // Only real user relations turn an unresolved catalog-parser name into
        // a mixed-query capability error. Missing/self/forward CTE references
        // retain their existing 42P01 diagnostic.
        for name in pg_catalog_query::ordinary_relations(sql) {
            for schema in &path {
                match context.pg_bind_relation(Some(schema.clone()), name.clone(), false) {
                    Some(Ok(_)) => {
                        shadowed.push(name.clone());
                        break;
                    }
                    Some(Err(error)) if crate::pg_conn::sqlstate(&error) == "42P01" => {}
                    Some(Err(error)) => {
                        return Err((crate::pg_conn::sqlstate(&error), error.to_string()));
                    }
                    None => {}
                }
            }
        }
        let Some(select) = pg_catalog_query::parse_shadowed(sql, &shadowed)? else {
            return Ok(None);
        };
        let mut query = Self {
            select,
            current_schema: path.first().cloned(),
            public_first,
            relation_path: path,
            cte_columns: CteColumns::new(),
            parameter_oids: Vec::new(),
            parameter_values: Vec::new(),
            standard_view_id: None,
        };
        query.parameters(oids)?;
        query.bind()?;
        query.validate_regclass_literals(context)?;
        if query.relations().any(|r| {
            matches!(
                r.name.as_str(),
                "information_schema.schemata"
                    | "information_schema.tables"
                    | "information_schema.views"
                    | "information_schema.columns"
                    | "information_schema.table_constraints"
                    | "information_schema.key_column_usage"
                    | "information_schema.referential_constraints"
                    | "information_schema.constraint_column_usage"
            )
        }) {
            let standard = context
                .pg_namespace_facts()
                .transpose()
                .map_err(|e| (crate::pg_conn::sqlstate(&e), e.to_string()))?
                .unwrap_or_default()
                .into_iter()
                .find_map(|f| f.standard)
                .ok_or_else(|| ("0A000", "standard schema identity is unavailable".into()))?;
            query.standard_view_id = Some([
                standard.schemata,
                standard.tables,
                standard.views,
                standard.columns,
                standard.table_constraints,
                standard.key_column_usage,
                standard.referential_constraints,
                standard.constraint_column_usage,
            ]);
        }
        Ok(Some(query))
    }
    // Literal regclass input is analyzed before Bind/Execute. In particular,
    // a dropped owned sequence must fail Parse, without a portal descriptor.
    // Provider rows and parameter values still use the execution snapshot.
    fn validate_regclass_literals(&mut self, context: &dyn TiDBContext) -> ParseResult<()> {
        let mut literals = Vec::new();
        visit_all_select_exprs(&mut self.select, &mut |expr| {
            if let Expr::Cast(value, CastType::Regclass) = expr
                && let Expr::Text(input) = value.as_ref()
            {
                literals.push(input.clone());
            }
            Ok::<_, (&'static str, String)>(())
        })?;
        if literals.is_empty() {
            return Ok(());
        }
        let Some(snapshot) = context.schema_snapshot() else {
            return Ok(());
        };
        let current = context
            .execute_query("SELECT DATABASE()", false, &CancellationToken::new())
            .map_err(|error| (crate::pg_conn::sqlstate(&error), error.to_string()))?;
        let database = match current
            .first()
            .and_then(|r| r.rows.first())
            .and_then(|r| r.first())
        {
            Some(Value::Text(name)) => name.as_str(),
            _ => "",
        };
        for input in literals {
            crate::pg_oid::resolve_in_path(
                &input,
                database,
                snapshot.as_ref(),
                &self.relation_path,
                &context
                    .pg_namespace_facts()
                    .transpose()
                    .map_err(|e| (crate::pg_conn::sqlstate(&e), e.to_string()))?
                    .unwrap_or_default(),
            )
            .map_err(|error| (crate::pg_conn::sqlstate(&error), error.to_string()))?;
        }
        Ok(())
    }

    pub(crate) fn classify(sql: &str) -> Option<Self> {
        Self::parse(sql).ok().flatten()
    }
    fn nested(&self, select: Select) -> Self {
        Self {
            select,
            current_schema: self.current_schema.clone(),
            public_first: self.public_first,
            relation_path: self.relation_path.clone(),
            cte_columns: self.cte_columns.clone(),
            parameter_oids: self.parameter_oids.clone(),
            parameter_values: self.parameter_values.clone(),
            standard_view_id: self.standard_view_id,
        }
    }
    fn correlated(
        &self,
        select: &Select,
        outer: Option<(&[Value], &Execution<'_>)>,
    ) -> ParseResult<Self> {
        let mut query = self.nested(select.clone());
        let local = query.clone();
        visit_select_exprs(&mut query.select, &mut |expr| {
            if let Expr::InSubquery(_, select)
            | Expr::ScalarSubquery(select)
            | Expr::ArraySubquery(select) = expr
            {
                let mut shadowed = local.relations().map(|r| r.alias.clone()).collect();
                self.correlate_qualified_descendants(select, &mut shadowed, outer)?;
            }
            if let Expr::Column(path) = expr {
                // Local aliases shadow outer ones; unqualified names resolve
                // locally first. Only unresolved names can be correlated.
                if local.column(path).is_ok()
                    || local.relations().any(|r| {
                        r.function
                            .as_ref()
                            .is_some_and(|function| match path.as_slice() {
                                [name] => function.columns.contains(name),
                                [alias, name] => {
                                    &r.alias == alias && function.columns.contains(name)
                                }
                                _ => false,
                            })
                    })
                {
                    return Ok(());
                }
                if path.len() > 1 && local.relations().any(|r| r.alias == path[path.len() - 2]) {
                    return Ok(());
                }
                *expr = self.correlated_column(path, outer)?;
            }
            Ok(())
        })?;
        Ok(query)
    }

    fn correlate_qualified_descendants(
        &self,
        select: &mut Select,
        shadowed: &mut Vec<String>,
        outer: Option<(&[Value], &Execution<'_>)>,
    ) -> ParseResult<()> {
        let inherited = shadowed.len();
        shadowed.push(select.from.alias.clone());
        shadowed.extend(select.joins.iter().map(|join| join.relation.alias.clone()));
        let result = visit_select_exprs(select, &mut |expr| {
            match expr {
                Expr::Column(path) if path.len() >= 2 => {
                    let alias = &path[path.len() - 2];
                    if !shadowed.contains(alias) && self.relations().any(|r| &r.alias == alias) {
                        *expr = self.correlated_column(path, outer)?;
                    }
                }
                Expr::InSubquery(_, child)
                | Expr::ScalarSubquery(child)
                | Expr::ArraySubquery(child) => {
                    self.correlate_qualified_descendants(child, shadowed, outer)?;
                }
                _ => {}
            }
            Ok(())
        });
        shadowed.truncate(inherited);
        result
    }

    fn correlated_column(
        &self,
        path: &[String],
        outer: Option<(&[Value], &Execution<'_>)>,
    ) -> ParseResult<Expr> {
        let (_, code, flags) = self.column(path)?;
        let value = match outer {
            None => Expr::Null,
            Some((row, execution)) => {
                let value = self
                    .evaluate(&Expr::Column(path.to_vec()), row, execution)
                    .map_err(|error| (crate::pg_conn::sqlstate(&error), error.to_string()))?;
                literal(&value, code)
            }
        };
        Ok(Expr::TypedLiteral(Box::new(value), code, flags))
    }
    // Parameters are indexed across the entire statement, including CTEs and
    // subqueries. An explicit cast or comparison with a bound column supplies
    // a type when the client leaves it unspecified.
    fn parameters(&mut self, supplied: &[u32]) -> ParseResult<()> {
        let mut select = self.select.clone();
        let mut count = 0;
        visit_all_select_exprs(&mut select, &mut |expr| {
            if let Expr::Parameter(index) = expr {
                count = count.max(*index + 1);
            }
            Ok::<_, (&'static str, String)>(())
        })?;
        if supplied.len() > count {
            return Err(("08P01", "too many parameter OIDs".into()));
        }
        self.parameter_oids = supplied.to_vec();
        self.parameter_oids.resize(count, 0);
        visit_all_select_exprs(&mut select, &mut |expr| {
            if let Expr::Cast(inner, target) = expr {
                if let Expr::Parameter(index) = **inner {
                    if self.parameter_oids[index] == 0 {
                        self.parameter_oids[index] = match target {
                            CastType::Oid => 26,
                            CastType::Xid => 28,
                            CastType::Boolean => 16,
                            CastType::Integer => 23,
                            CastType::Smallint => 21,
                            CastType::Varchar => 1043,
                            CastType::Text => 25,
                            CastType::Name => 19,
                            _ => 0,
                        };
                    }
                }
            }
            Ok::<_, (&'static str, String)>(())
        })?;
        let mut inferred = self.parameter_oids.clone();
        // Resolve comparisons in their own scope. CTE and nested SELECT
        // parameters can still use explicit casts, or a client-supplied OID.
        visit_select_exprs(&mut select, &mut |expr| {
            let Expr::Equal(left, right) = expr else {
                return Ok::<_, (&'static str, String)>(());
            };
            for (parameter, column) in [
                (left.as_ref(), right.as_ref()),
                (right.as_ref(), left.as_ref()),
            ] {
                if let (Expr::Parameter(index), Expr::Column(path)) = (parameter, column)
                    && inferred[*index] == 0
                    && let Ok((_, code, _)) = self.column(path)
                {
                    use crate::pg_result::CatalogColumnType as Type;
                    inferred[*index] = match code {
                        code if code == Type::Name as u8 => 19,
                        code if textual_type(code) => 25,
                        crate::pg_oid::OID_TYPE => 26,
                        2 => 21,
                        3 => 23,
                        8 => 20,
                        _ => 0,
                    };
                }
            }
            Ok(())
        })?;
        self.parameter_oids = inferred;
        for oid in &self.parameter_oids {
            catalog_parameter_type(*oid)?;
        }
        Ok(())
    }
    pub(crate) fn refresh_execution_path(&mut self, path: Vec<String>) {
        self.current_schema = path.first().cloned();
        self.relation_path = path;
    }

    pub(crate) fn parameter_oids(&self) -> &[u32] {
        &self.parameter_oids
    }
    pub(crate) fn bind_values(&mut self, values: Vec<Expr>) -> ParseResult<()> {
        if values.len() != self.parameter_oids.len() {
            return Err(("08P01", "catalog parameter count mismatch".into()));
        }
        self.parameter_values = values;
        Ok(())
    }
    fn bind(&mut self) -> ParseResult<()> {
        for (cte_index, cte) in self.select.ctes.clone().into_iter().enumerate() {
            let mut query = self.nested(cte.query);
            query.bind()?;
            if query.select.projections.len() > MAX_CATALOG_CTE_COLUMNS {
                return Err(("0A000", "catalog CTEs exceed the column limit".into()));
            }
            self.cte_columns.extend(query.cte_columns.clone());
            let fields = query
                .select
                .projections
                .iter()
                .map(|p| {
                    query
                        .expr_type(&p.expr)
                        .map(|(code, flags)| MaterializedColumn {
                            name: p.name.clone(),
                            code,
                            flags,
                            // Direct catalog columns retain their origin through
                            // both named CTEs and derived tables, independently of aliases.
                            catalog_origin: query.catalog_origin(&p.expr),
                        })
                })
                .collect::<ParseResult<Vec<_>>>()?;
            self.cte_columns.insert(cte.id, fields);
            self.select.ctes[cte_index].query = query.select;
        }
        // NATURAL and USING compare merged columns and expose them once in
        // unqualified references and SELECT *. Qualified columns retain slots.
        for index in 0..self.select.joins.len() {
            let join = &self.select.joins[index];
            let natural = join.natural;
            if !natural && join.using.is_empty() {
                continue;
            }
            let right = join.relation.clone();
            let names = if natural {
                self.relation_names(&right)?
            } else {
                join.using.clone()
            };
            let mut scope = self.clone();
            scope.select.joins.truncate(index);
            let mut on = Expr::Boolean(true);
            let mut seen = std::collections::HashSet::new();
            for name in names {
                if !seen.insert(name.clone()) {
                    return Err(("42702", "ambiguous merged JOIN column".into()));
                }
                let field = scope.column(std::slice::from_ref(&name));
                if field.as_ref().is_err_and(|(code, _)| *code == "42702") {
                    return Err(field.unwrap_err());
                }
                if !natural {
                    let right_field = self.column(&[right.alias.clone(), name.clone()]);
                    if right_field
                        .as_ref()
                        .is_err_and(|(code, _)| *code == "42702")
                    {
                        return Err(right_field.unwrap_err());
                    }
                    let (Ok((_, left_type, _)), Ok((_, right_type, _))) = (&field, right_field)
                    else {
                        return Err((
                            "42703",
                            format!("JOIN USING column {name} must exist on both sides"),
                        ));
                    };
                    if *left_type != right_type {
                        return Err((
                            "0A000",
                            "catalog JOIN USING requires matching column types".into(),
                        ));
                    }
                }
                if field.is_ok() {
                    let left = scope
                        .relations()
                        .find(|r| scope.column(&[r.alias.clone(), name.clone()]).is_ok())
                        .unwrap();
                    on = Expr::And(
                        Box::new(on),
                        Box::new(Expr::Equal(
                            Box::new(Expr::Column(vec![left.alias.clone(), name.clone()])),
                            Box::new(Expr::Column(vec![right.alias.clone(), name.clone()])),
                        )),
                    );
                }
            }
            self.select.joins[index].on = on;
        }
        let mut expanded = Vec::new();
        for projection in &self.select.projections {
            if projection.expr == Expr::Column(vec!["*".into()]) {
                let mut seen = std::collections::HashSet::new();
                let mut wildcard = Vec::new();
                for (index, relation) in self.relations().enumerate() {
                    let names = self.relation_names(relation)?;
                    let join = index.checked_sub(1).map(|i| &self.select.joins[i]);
                    let merged = |name: &String| {
                        join.is_some_and(|j| {
                            if j.natural {
                                names.contains(name)
                            } else {
                                j.using.contains(name)
                            }
                        })
                    };
                    if let Some(join) = join.filter(|j| j.natural || !j.using.is_empty()) {
                        // NATURAL keeps left column order. USING lists the merged columns explicitly.
                        let (mut common, remaining): (Vec<pg_catalog_query::Projection>, Vec<_>) =
                            wildcard
                                .into_iter()
                                .partition(|p: &pg_catalog_query::Projection| merged(&p.name));
                        if !join.natural {
                            common.sort_by_key(|p| {
                                join.using.iter().position(|name| name == &p.name)
                            });
                        }
                        common.extend(remaining);
                        wildcard = common;
                    }
                    for name in &names {
                        if merged(name) && seen.contains(name) {
                            continue;
                        }
                        seen.insert(name.clone());
                        wildcard.push(pg_catalog_query::Projection {
                            expr: Expr::Column(vec![relation.alias.clone(), name.clone()]),
                            name: name.clone(),
                        });
                    }
                }
                expanded.extend(wildcard);
            } else {
                expanded.push(projection.clone());
            }
        }
        self.select.projections = expanded;
        self.order_cartesian_joins()?;
        for index in 0..self.select.unions.len() {
            let mut query = self.nested(self.select.unions[index].1.clone());
            query.bind()?;
            self.cte_columns.extend(query.cte_columns.clone());
            if query.select.projections.len() != self.select.projections.len() {
                return Err(("42601", "UNION requires matching column counts".into()));
            }
            for column in 0..self.select.projections.len() {
                let left = self.select.projections[column].expr.clone();
                let right = query.select.projections[column].expr.clone();
                let a = self.expr_type(&left)?.0;
                let b = query.expr_type(&right)?.0;
                if a != b {
                    if numeric_type(a) && numeric_type(b) {
                        // All arms share the promoted type announced in RowDescription.
                        self.select.projections[column].expr =
                            Expr::Cast(Box::new(left), CastType::Bigint);
                        for (_, previous) in &mut self.select.unions[..index] {
                            previous.projections[column].expr = Expr::Cast(
                                Box::new(previous.projections[column].expr.clone()),
                                CastType::Bigint,
                            );
                        }
                        query.select.projections[column].expr =
                            Expr::Cast(Box::new(right), CastType::Bigint);
                    } else {
                        return Err(("42804", "UNION catalog types do not match".into()));
                    }
                }
            }
            self.select.unions[index].1 = query.select;
        }
        // Bind subqueries independently: outer relation aliases never leak in.
        let mut select = self.select.clone();
        visit_select_exprs(&mut select, &mut |expr| {
            if let Expr::InSubquery(_, select) = expr {
                let mut query = self.nested((**select).clone());
                query.bind()?;
                self.cte_columns.extend(query.cte_columns);
            }
            Ok(())
        })?;
        for (_, arm) in &self.select.unions {
            self.nested(arm.clone()).validate()?;
        }
        self.validate()
    }
    // For a connected list of inner cross joins, evaluate qualified equality
    // predicates as soon as their input relations are present. Keep other WHERE
    // predicates in place. This avoids materializing a Cartesian product before
    // filtering catalog keys, without increasing the row or comparison budgets.
    fn order_cartesian_joins(&mut self) -> ParseResult<()> {
        let Some(filter) = &self.select.filter else {
            return Ok(());
        };
        if self.select.joins.len() < 2
            || !self.select.joins.iter().any(|join| {
                join.relation.name == "generate_series" && join.relation.function.is_some()
            })
            || self
                .select
                .joins
                .iter()
                .any(|join| join.left || join.natural || join.on != Expr::Boolean(true))
            || self.relations().any(|relation| {
                relation.function.as_ref().is_some_and(|function| {
                    relation.name != "generate_series" || !constant_series(&function.expr)
                })
            })
        {
            return Ok(());
        }
        let relations: Vec<_> = self.relations().cloned().collect();
        let aliases: std::collections::HashMap<_, _> = relations
            .iter()
            .enumerate()
            .map(|(i, relation)| (relation.alias.as_str(), 1u16 << i))
            .collect();
        if aliases.len() != relations.len() {
            return Ok(());
        }
        let mut terms = Vec::new();
        catalog_conjuncts(filter, &mut terms);
        let mut predicates = Vec::new();
        for term in terms {
            let mask = match term {
                Expr::Equal(left, right) => catalog_equality_inputs(left, &aliases)
                    .zip(catalog_equality_inputs(right, &aliases))
                    .map_or(0, |(left, right)| left | right),
                _ => 0,
            };
            if mask != 0 {
                self.expr_type(term)?;
            }
            predicates.push((mask, term.clone()));
        }
        let mut seen = 0;
        let mut order = Vec::with_capacity(relations.len());
        for _ in &relations {
            let next = (0..relations.len())
                .filter(|i| seen & (1 << i) == 0)
                .filter_map(|i| {
                    let bit = 1 << i;
                    let ready = |mask: u16| mask & bit != 0 && mask & !(seen | bit) == 0;
                    let connected = predicates
                        .iter()
                        .any(|(mask, _)| ready(*mask) && mask & seen != 0);
                    (seen == 0 || connected).then(|| {
                        let score = predicates.iter().filter(|(mask, _)| ready(*mask)).count();
                        (score, std::cmp::Reverse(i))
                    })
                })
                .max();
            let Some((_, std::cmp::Reverse(i))) = next else {
                return Ok(());
            };
            seen |= 1 << i;
            order.push(i);
        }
        let mut seen = 1 << order[0];
        let mut joins = Vec::new();
        for &i in &order[1..] {
            let bit = 1 << i;
            seen |= bit;
            let mut on = None;
            predicates.retain(|(mask, term)| {
                if mask & bit != 0 && mask & !seen == 0 {
                    and_catalog_term(&mut on, term.clone());
                    false
                } else {
                    true
                }
            });
            joins.push(pg_catalog_query::Join {
                left: false,
                natural: false,
                using: Vec::new(),
                relation: relations[i].clone(),
                on: on.expect("connected join has a predicate"),
            });
        }
        self.select.from = relations[order[0]].clone();
        self.select.joins = joins;
        self.select.filter = predicates.into_iter().fold(None, |mut filter, (_, term)| {
            and_catalog_term(&mut filter, term);
            filter
        });
        Ok(())
    }
    fn validate(&self) -> ParseResult<()> {
        let mut aliases = std::collections::HashSet::new();
        for (index, relation) in self.relations().enumerate() {
            if let Some(function) = &relation.function {
                if index == 0 && relation.name != "generate_series" {
                    return Err((
                        "0A000",
                        "catalog table functions require a left source".into(),
                    ));
                }
                let mut scope = self.clone();
                scope.select.joins.truncate(index.saturating_sub(1));
                if index == 0 {
                    scope.select.from.function = None;
                }
                scope.expr_type(&function.expr)?;
                if index != 0
                    && relation.name == "generate_series"
                    && !constant_series(&function.expr)
                {
                    return Err((
                        "0A000",
                        "catalog joined generate_series requires int4 constants".into(),
                    ));
                }
                if function.ordinality && relation.name != "unnest" {
                    return Err(("0A000", "ordinality requires unnest".into()));
                }
            }
            if relation.function.is_none()
                && relation.cte_id.is_none()
                && !matches!(
                    relation.name.as_str(),
                    "information_schema.schemata"
                        | "information_schema.tables"
                        | "information_schema.views"
                        | "information_schema.columns"
                        | "information_schema.table_constraints"
                        | "information_schema.key_column_usage"
                        | "information_schema.referential_constraints"
                        | "information_schema.constraint_column_usage"
                        | "__pg_scalar"
                        | "pg_user"
                        | "pg_roles"
                        | "pg_auth_members"
                        | "pg_shadow"
                        | "pg_authid"
                        | "pg_class"
                        | "pg_attribute"
                        | "pg_type"
                        | "pg_attrdef"
                        | "pg_index"
                        | "pg_indexes"
                        | "pg_constraint"
                        | "pg_proc"
                        | "pg_language"
                        | "pg_operator"
                        | "pg_aggregate"
                        | "pg_depend"
                        | "pg_database"
                        | "pg_locks"
                        | "pg_namespace"
                        | "pg_tablespace"
                        | "pg_description"
                        | "pg_shdescription"
                        | "pg_sequence"
                        | "pg_foreign_table"
                        | "pg_foreign_server"
                        | "pg_foreign_data_wrapper"
                        | "pg_collation"
                        | "pg_opfamily"
                        | "pg_settings"
                        | "pg_am"
                        | "pg_amop"
                        | "pg_amproc"
                        | "pg_policy"
                        | "pg_trigger"
                        | "pg_rewrite"
                        | "pg_inherits"
                        | "pg_statistic_ext"
                        | "pg_publication"
                        | "pg_publication_rel"
                        | "pg_publication_namespace"
                        | "pg_opclass"
                )
            {
                return Err(("0A000", "catalog provider is not implemented yet".into()));
            }
            if !aliases.insert(&relation.alias) {
                return Err(("42712", "duplicate catalog relation alias".into()));
            }
        }
        for (index, join) in self.select.joins.iter().enumerate() {
            reject_nested_catalog_srf(&join.on)?;
            // ON binds only to the accumulated left side and this right side.
            // Later aliases must not accidentally read uninitialized row slots.
            let mut scope = self.clone();
            scope.select.joins.truncate(index + 1);
            if has_aggregate(&join.on) || scope.expr_type(&join.on)?.0 != 1 {
                return Err(("0A000", "catalog JOIN must be a predicate".into()));
            }
        }
        if self
            .select
            .projections
            .iter()
            .filter(|p| matches!(p.expr, Expr::RowNumber { .. }))
            .count()
            > 1
        {
            return Err((
                "0A000",
                "catalog SELECT supports one row_number window".into(),
            ));
        }
        for projection in &self.select.projections {
            if let Some((input, _)) = expand_index_key(&projection.expr) {
                reject_nested_catalog_srf(input)?;
            } else if let Expr::Call(path, args) = &projection.expr
                && matches!(
                    path.last().map(String::as_str),
                    Some("unnest" | "pg_partition_ancestors")
                )
            {
                for arg in args {
                    reject_nested_catalog_srf(arg)?;
                }
            } else {
                reject_nested_catalog_srf(&projection.expr)?;
            }
            self.expr_type(&projection.expr)?;
        }
        if let Some(filter) = &self.select.filter {
            reject_nested_catalog_srf(filter)?;
            if has_aggregate(filter) || self.expr_type(filter)?.0 != 1 {
                return Err(("0A000", "catalog WHERE must be a predicate".into()));
            }
        }
        for order in &self.select.order {
            let expr = self.order_expr(&order.expr)?;
            reject_nested_catalog_srf(expr)?;
            self.expr_type(expr)?;
            if matches!(expr, Expr::RowNumber { .. }) {
                return Err((
                    "0A000",
                    "order a catalog window from an outer SELECT".into(),
                ));
            }
            if has_aggregate(expr) {
                return Err(("0A000", "catalog aggregate ordering is unsupported".into()));
            }
            if (self.select.distinct || !self.select.unions.is_empty())
                && !self.select.projections.iter().any(|p| &p.expr == expr)
            {
                return Err((
                    "0A000",
                    "DISTINCT/UNION ORDER BY requires an output column".into(),
                ));
            }
        }
        if self
            .select
            .projections
            .iter()
            .any(|p| has_aggregate(&p.expr))
        {
            for p in &self.select.projections {
                if ungrouped_column(&p.expr) || matches!(p.expr, Expr::RowNumber { .. }) {
                    return Err((
                        "42803",
                        "catalog aggregate contains an ungrouped column".into(),
                    ));
                }
            }
        }
        Ok(())
    }
    fn order_expr<'a>(&'a self, expr: &'a Expr) -> ParseResult<&'a Expr> {
        if let Expr::Integer(position) = expr {
            return usize::try_from(*position)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| self.select.projections.get(n))
                .map(|p| &p.expr)
                .ok_or_else(|| {
                    (
                        "42P10",
                        "catalog ORDER BY position is not in select list".into(),
                    )
                });
        }
        if let Expr::Column(path) = expr {
            if let [name] = path.as_slice() {
                let mut projections = self
                    .select
                    .projections
                    .iter()
                    .filter(|projection| projection.name == *name);
                if let Some(projection) = projections.next() {
                    if projections.next().is_some() {
                        return Err(("0A000", "ambiguous catalog ORDER BY alias".into()));
                    }
                    return Ok(&projection.expr);
                }
            }
        }
        Ok(expr)
    }
    fn relation_names(&self, relation: &pg_catalog_query::Relation) -> ParseResult<Vec<String>> {
        if let Some(id) = relation.cte_id {
            Ok(self.cte_columns[&id]
                .iter()
                .map(|field| field.name.clone())
                .collect())
        } else {
            Err((
                "0A000",
                "catalog wildcard expansion requires a CTE source".into(),
            ))
        }
    }
    fn column(&self, path: &[String]) -> ParseResult<(usize, u8, usize)> {
        let name = path.last().unwrap().as_str();
        let qualifier = match path {
            [_] => None,
            [qualifier, _] => Some(qualifier.as_str()),
            [catalog, relation, _]
                if catalog == "pg_catalog"
                    || (catalog == "information_schema"
                        && matches!(relation.as_str(), "schemata" | "tables")) =>
            {
                Some(relation.as_str())
            }
            _ => return Err(("0A000", "unsupported column qualification".into())),
        };
        let mut found = None;
        for (index, relation) in self.relations().enumerate() {
            if (path.len() == 3 && relation.cte_id.is_some())
                || qualifier.is_some_and(|q| q != relation.alias)
            {
                continue;
            }
            let boolean = astersql_parser_mysql::r#type::IsBooleanFlag;
            let field = if let Some(function) = &relation.function {
                let mut scope = self.clone();
                scope.select.joins.truncate(index.saturating_sub(1));
                if index == 0 {
                    scope.select.from.function = None;
                }
                let mut matches = function
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| n.as_str() == name);
                let field = matches
                    .next()
                    .map(|(slot, _)| {
                        if slot == 1 {
                            Ok((slot, 8, 0))
                        } else {
                            scope
                                .expr_type(&function.expr)
                                .map(|(code, flags)| (slot, code, flags))
                        }
                    })
                    .transpose()?;
                if matches.next().is_some() {
                    return Err(("42702", "ambiguous table function column".into()));
                }
                field
            } else if let Some(id) = relation.cte_id {
                let fields = &self.cte_columns[&id];
                let mut matches = fields
                    .iter()
                    .enumerate()
                    .filter(|(_, field)| field.name == name);
                let field = matches
                    .next()
                    .map(|(slot, field)| (slot, field.code, field.flags));
                if matches.next().is_some() {
                    return Err(("42702", "ambiguous CTE column".into()));
                }
                field
            } else {
                match (relation.name.as_str(), name) {
                    (
                        "information_schema.columns",
                        "collation_catalog" | "collation_schema" | "collation_name",
                    ) => {
                        return Err((
                            "0A000",
                            "PostgreSQL column collation identity is unavailable".into(),
                        ));
                    }
                    ("information_schema.constraint_column_usage", column) => {
                        CONSTRAINT_COLUMN_USAGE_COLUMNS
                            .iter()
                            .position(|n| *n == column)
                            .map(|slot| (slot, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("information_schema.referential_constraints", column) => {
                        REFERENTIAL_CONSTRAINTS_COLUMNS
                            .iter()
                            .position(|n| *n == column)
                            .map(|slot| {
                                (
                                    slot,
                                    if slot < 6 {
                                        crate::pg_result::CatalogColumnType::Name as u8
                                    } else {
                                        crate::pg_result::CatalogColumnType::Varchar as u8
                                    },
                                    0,
                                )
                            })
                    }
                    ("information_schema.key_column_usage", column) => KEY_COLUMN_USAGE_COLUMNS
                        .iter()
                        .position(|n| *n == column)
                        .map(|slot| {
                            (
                                slot,
                                if slot < 7 {
                                    crate::pg_result::CatalogColumnType::Name as u8
                                } else {
                                    3
                                },
                                0,
                            )
                        }),
                    ("information_schema.table_constraints", column) => TABLE_CONSTRAINTS_COLUMNS
                        .iter()
                        .position(|n| *n == column)
                        .map(|slot| {
                            (
                                slot,
                                if slot < 6 {
                                    crate::pg_result::CatalogColumnType::Name as u8
                                } else if slot == 6 {
                                    crate::pg_result::CatalogColumnType::Varchar as u8
                                } else {
                                    crate::pg_result::CatalogColumnType::YesOrNo as u8
                                },
                                0,
                            )
                        }),
                    ("information_schema.columns", column) => STANDARD_COLUMNS
                        .iter()
                        .find(|(name, _)| *name == column)
                        .map(|(_, slot)| (*slot, standard_column_type(*slot), 0)),
                    ("information_schema.views", column) => {
                        VIEWS_COLUMNS.iter().position(|n| *n == column).map(|slot| {
                            (
                                slot,
                                if slot < 3 {
                                    crate::pg_result::CatalogColumnType::Name as u8
                                } else if slot >= 5 {
                                    crate::pg_result::CatalogColumnType::YesOrNo as u8
                                } else {
                                    crate::pg_result::CatalogColumnType::Varchar as u8
                                },
                                0,
                            )
                        })
                    }
                    ("information_schema.tables", column) => TABLES_COLUMNS
                        .iter()
                        .position(|n| *n == column)
                        .map(|slot| {
                            (
                                slot,
                                if tables_identifier(slot) {
                                    crate::pg_result::CatalogColumnType::Name as u8
                                } else if matches!(slot, 9 | 10) {
                                    crate::pg_result::CatalogColumnType::YesOrNo as u8
                                } else {
                                    crate::pg_result::CatalogColumnType::Varchar as u8
                                },
                                0,
                            )
                        }),
                    ("information_schema.schemata", column) => SCHEMATA_COLUMNS
                        .iter()
                        .position(|n| *n == column)
                        .map(|slot| {
                            (
                                slot,
                                if slot == 6 {
                                    crate::pg_result::CatalogColumnType::Varchar as u8
                                } else {
                                    crate::pg_result::CatalogColumnType::Name as u8
                                },
                                0,
                            )
                        }),
                    ("pg_policy", "polpermissive") => Some((4, 1, boolean)),
                    ("pg_trigger", "tgisinternal") => Some((4, 1, boolean)),
                    ("pg_rewrite", "is_instead") => Some((5, 1, boolean)),
                    ("pg_class", "oid") => Some((0, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_class", "relname") => {
                        Some((1, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_class", "relnamespace") => Some((2, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_class", "relkind") => Some((
                        3,
                        crate::pg_result::CatalogColumnType::InternalChar as u8,
                        0,
                    )),
                    ("pg_database", "oid") => Some((0, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_database", "datname") => {
                        Some((1, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_database", "encoding") => Some((10, 3, 0)),
                    ("pg_database", "datlocprovider") => Some((
                        11,
                        crate::pg_result::CatalogColumnType::InternalChar as u8,
                        0,
                    )),
                    ("pg_database", "datcollate") => Some((12, 253, 0)),
                    ("pg_database", "datctype") => Some((13, 253, 0)),
                    ("pg_database", "datlocale") => Some((14, 253, 0)),
                    ("pg_database", "daticurules") => Some((15, 253, 0)),
                    ("pg_database", "datistemplate") => Some((3, 1, boolean)),
                    ("pg_database", "datallowconn") => Some((4, 1, boolean)),
                    ("pg_database", "datdba") => Some((5, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_database", "datacl") => {
                        Some((6, crate::pg_result::CatalogColumnType::AclArray as u8, 0))
                    }
                    ("pg_namespace", "oid") => Some((0, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_namespace", "nspname") => {
                        Some((1, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_namespace", "nspowner") => Some((5, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_namespace", "nspacl") => {
                        Some((6, crate::pg_result::CatalogColumnType::AclArray as u8, 0))
                    }
                    ("pg_namespace", "xmin") => {
                        Some((8, crate::pg_result::CatalogColumnType::Xid as u8, 0))
                    }
                    ("pg_tablespace", "oid") => Some((0, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_tablespace", "spcname") => {
                        Some((1, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_tablespace", "spcowner") => Some((5, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_tablespace", "spcacl") => {
                        Some((8, crate::pg_result::CatalogColumnType::AclArray as u8, 0))
                    }
                    ("pg_tablespace", "spcoptions") => {
                        Some((10, crate::pg_result::CatalogColumnType::TextArray as u8, 0))
                    }
                    ("pg_authid", "oid") => Some((0, crate::pg_oid::OID_TYPE, 0)),
                    ("pg_authid", "rolname") => {
                        Some((1, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_user" | "pg_shadow", "usename") | ("pg_roles", "rolname") => {
                        Some((1, crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_user" | "pg_shadow", "usesysid") | ("pg_roles", "oid") => {
                        Some((0, crate::pg_oid::OID_TYPE, 0))
                    }
                    ("pg_auth_members", column @ ("oid" | "roleid" | "member" | "grantor")) => {
                        Some((
                            ["oid", "roleid", "member", "grantor"]
                                .iter()
                                .position(|n| *n == column)
                                .unwrap(),
                            crate::pg_oid::OID_TYPE,
                            0,
                        ))
                    }
                    (
                        "pg_auth_members",
                        column @ ("admin_option" | "inherit_option" | "set_option"),
                    ) => Some((
                        4 + ["admin_option", "inherit_option", "set_option"]
                            .iter()
                            .position(|n| *n == column)
                            .unwrap(),
                        1,
                        boolean,
                    )),
                    ("pg_roles", "rolcanlogin") => Some((2, 1, boolean)),
                    ("pg_roles", "rolinherit") => Some((12, 1, boolean)),
                    ("pg_roles", "rolcreaterole") => Some((13, 1, boolean)),
                    ("pg_roles", "rolconnlimit") => Some((14, 3, 0)),
                    ("pg_user" | "pg_shadow", "usesuper") | ("pg_roles", "rolsuper") => {
                        Some((3, 1, boolean))
                    }
                    ("pg_user" | "pg_shadow", "usecreatedb") | ("pg_roles", "rolcreatedb") => {
                        Some((4, 1, boolean))
                    }
                    ("pg_user" | "pg_shadow", "userepl") | ("pg_roles", "rolreplication") => {
                        Some((5, 1, boolean))
                    }
                    ("pg_user" | "pg_shadow", "usebypassrls") | ("pg_roles", "rolbypassrls") => {
                        Some((6, 1, boolean))
                    }
                    ("pg_user" | "pg_shadow", "passwd") | ("pg_roles", "rolpassword") => {
                        Some((7, 253, 0))
                    }
                    ("pg_user" | "pg_shadow", "valuntil") | ("pg_roles", "rolvaliduntil") => {
                        Some((8, astersql_parser_mysql::r#type::TypePgTimestampTz, 0))
                    }
                    ("pg_user" | "pg_shadow", "useconfig") | ("pg_roles", "rolconfig") => {
                        Some((9, crate::pg_result::CatalogColumnType::TextArray as u8, 0))
                    }
                    ("pg_authid", "rolpassword") => Some((2, 253, 0)),
                    ("pg_locks", "transactionid") => {
                        Some((0, crate::pg_result::CatalogColumnType::Xid as u8, 0))
                    }
                    ("pg_description" | "pg_shdescription", _) => {
                        description_column(&relation.name, name)
                    }
                    _ => column_catalog_field(&relation.name, name),
                }
            };
            if let Some((slot, code, flags)) = field {
                if found.is_some() {
                    if qualifier.is_none() && index > 0 {
                        let join = &self.select.joins[index - 1];
                        if join.natural || join.using.iter().any(|column| column == name) {
                            continue;
                        }
                    }
                    return Err(("42702", "ambiguous catalog column".into()));
                }
                found = Some((index * CATALOG_ROW_WIDTH + slot, code, flags));
            }
        }
        if let Some(field) = found {
            return Ok(field);
        }
        if self.relations().any(|r| {
            matches!(
                r.name.as_str(),
                "information_schema.schemata"
                    | "information_schema.tables"
                    | "information_schema.views"
                    | "information_schema.columns"
                    | "information_schema.table_constraints"
                    | "information_schema.key_column_usage"
                    | "information_schema.referential_constraints"
                    | "information_schema.constraint_column_usage"
            ) && qualifier.is_none_or(|q| q == r.alias)
                || (matches!(
                    r.name.as_str(),
                    "pg_tablespace"
                        | "pg_foreign_data_wrapper"
                        | "pg_foreign_server"
                        | "pg_foreign_table"
                        | "pg_trigger"
                        | "pg_policy"
                        | "pg_rewrite"
                        | "pg_collation"
                        | "pg_opfamily"
                        | "pg_opclass"
                        | "pg_amop"
                        | "pg_amproc"
                ) && qualifier.is_none_or(|q| q == r.alias)
                    && !matches!(
                        path.last().map(String::as_str),
                        Some("tableoid" | "xmin" | "cmin" | "xmax" | "cmax" | "ctid")
                    ))
        }) {
            return Err(("42703", format!("column {} does not exist", path.join("."))));
        }
        Err((
            "0A000",
            format!("unsupported catalog column {}", path.join(".")),
        ))
    }
    fn oid_literal_pair(&self, left: &Expr, right: &Expr) -> ParseResult<Option<(bool, i64)>> {
        let (is_left, literal, operand) = match (left, right) {
            (Expr::Text(literal), operand) => (true, literal, operand),
            (operand, Expr::Text(literal)) => (false, literal, operand),
            _ => return Ok(None),
        };
        if !matches!(
            self.expr_type(operand)?.0,
            crate::pg_oid::OID_TYPE | crate::pg_oid::REGCLASS_TYPE
        ) {
            return Ok(None);
        }
        literal
            .trim()
            .parse::<u32>()
            .map(|oid| Some((is_left, i64::from(oid))))
            .map_err(|_| ("22P02", "invalid input syntax for catalog OID".into()))
    }

    fn oid_array_literal(
        &self,
        left: &Expr,
        right: &Expr,
    ) -> ParseResult<Option<(bool, Vec<Value>)>> {
        let (left, literal, operand) = match (left, right) {
            (Expr::Text(literal), operand) => (true, literal, operand),
            (operand, Expr::Text(literal)) => (false, literal, operand),
            _ => return Ok(None),
        };
        if self.expr_type(operand)?.0 != crate::pg_result::CatalogColumnType::OidArray as u8 {
            return Ok(None);
        }
        let invalid = |_| ("22P02", "invalid input syntax for catalog OID array".into());
        let values = crate::pg_result::catalog_array_items(literal).map_err(invalid)?;
        let mut result = Vec::new();
        for item in values {
            result.push(match item {
                Some(text) => Value::Signed(i64::from(text.parse::<u32>().map_err(|_| {
                    ("22P02", "invalid input syntax for catalog OID array".into())
                })?)),
                None => Value::Null,
            });
        }
        Ok(Some((left, result)))
    }
    fn expr_type(&self, expr: &Expr) -> ParseResult<(u8, usize)> {
        match expr {
            Expr::Column(path) => self.column(path).map(|(_, code, flags)| (code, flags)),
            Expr::RowNumber {
                partition, order, ..
            } => {
                if !numeric_type(self.column(partition)?.1) || !numeric_type(self.column(order)?.1)
                {
                    return Err(("0A000", "catalog window keys must be integers".into()));
                }
                Ok((8, 0))
            }
            Expr::Parameter(index) => catalog_parameter_type(self.parameter_oids[*index]),
            Expr::Null | Expr::Text(_) => Ok((253, 0)),
            Expr::TypedLiteral(_, code, flags) => Ok((*code, *flags)),
            Expr::ArraySubquery(select) => {
                let mut query = self.correlated(select, None)?;
                query.bind()?;
                if query.select.projections.len() != 1
                    || !textual_type(query.expr_type(&query.select.projections[0].expr)?.0)
                {
                    return Err(("0A000", "catalog ARRAY requires one text column".into()));
                }
                let element = query.expr_type(&query.select.projections[0].expr)?.0;
                use crate::pg_result::CatalogColumnType::{
                    Name, NameArray, TextArray, Varchar, VarcharArray,
                };
                Ok((
                    if element == Name as u8 {
                        NameArray
                    } else if element == Varchar as u8 {
                        VarcharArray
                    } else {
                        TextArray
                    } as u8,
                    0,
                ))
            }
            Expr::ScalarSubquery(select) => {
                let mut query = self.correlated(select, None)?;
                query.bind()?;
                if query.select.projections.len() != 1 {
                    return Err(("42601", "scalar subquery requires one column".into()));
                }
                query.expr_type(&query.select.projections[0].expr)
            }
            Expr::Any(value, input) => {
                let code = self.expr_type(input)?.0;
                use crate::pg_result::CatalogColumnType as Type;
                let element = match code {
                    c if c == Type::InternalCharArray as u8 => Type::InternalChar as u8,
                    c if c == Type::NameArray as u8 => Type::Name as u8,
                    _ => numeric_array_element(code)
                        .ok_or_else(|| ("0A000", "unsupported catalog ANY array type".into()))?,
                };
                self.expr_type(&Expr::Equal(
                    value.clone(),
                    Box::new(Expr::TypedLiteral(Box::new(Expr::Null), element, 0)),
                ))?;
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::ArrayUnnest { input, projection } => {
                let element = numeric_array_element(self.expr_type(input)?.0)
                    .ok_or_else(|| ("0A000", "unnest requires a numeric catalog array".into()))?;
                let projection = unnest_projection(
                    projection,
                    &Expr::TypedLiteral(Box::new(Expr::Null), element, 0),
                )?;
                let code = self.expr_type(&projection)?.0;
                let array = match code {
                    2 => crate::pg_result::CatalogColumnType::Int2Array,
                    3 => crate::pg_result::CatalogColumnType::Int4Array,
                    8 => crate::pg_result::CatalogColumnType::Int8Array,
                    crate::pg_oid::OID_TYPE => crate::pg_result::CatalogColumnType::OidArray,
                    253 => crate::pg_result::CatalogColumnType::TextArray,
                    c if c == crate::pg_result::CatalogColumnType::Varchar as u8 => {
                        crate::pg_result::CatalogColumnType::VarcharArray
                    }
                    _ => return Err(("0A000", "unsupported unnest projection type".into())),
                };
                Ok((array as u8, 0))
            }
            Expr::CountRows => Ok((8, 0)),
            Expr::ArrayAgg(inner, order) => {
                for key in order {
                    self.expr_type(&key.expr)?;
                }
                let array = match self.expr_type(inner)?.0 {
                    8 => crate::pg_result::CatalogColumnType::Int8Array,
                    crate::pg_oid::OID_TYPE => crate::pg_result::CatalogColumnType::OidArray,
                    _ => return Err(("0A000", "array_agg requires bigint or oid input".into())),
                };
                Ok((array as u8, 0))
            }
            Expr::Arithmetic(left, op, right) => {
                if matches!(op, '*' | '&') {
                    let operand = |expr: &Expr| match expr {
                        Expr::Null => Ok(0),
                        Expr::Integer(n) if i32::try_from(*n).is_ok() => Ok(3),
                        _ => self.expr_type(expr).map(|(code, _)| code),
                    };
                    let (a, b) = (operand(left)?, operand(right)?);
                    if matches!(a, 0 | 2 | 3 | 8)
                        && matches!(b, 0 | 2 | 3 | 8)
                        && (a != 0 || b != 0)
                    {
                        // Integer operators promote to the widest input. An
                        // untyped NULL takes its integer peer's type.
                        return Ok((a.max(b), 0));
                    }
                    let operation = if *op == '*' {
                        "multiplication"
                    } else {
                        "bitwise AND"
                    };
                    return Err(("0A000", format!("unsupported catalog {operation} types")));
                }
                let a = self.expr_type(left)?.0;
                let b = self.expr_type(right)?.0;
                if *op == '|'
                    && (textual_type(a) || matches!(**left, Expr::Null))
                    && (textual_type(b) || matches!(**right, Expr::Null))
                {
                    return Ok((253, 0));
                }
                if matches!(op, '-' | '%')
                    && (numeric_type(a) || matches!(**left, Expr::Null))
                    && (numeric_type(b) || matches!(**right, Expr::Null))
                {
                    return Ok((8, 0));
                }
                Err(("0A000", "unsupported catalog arithmetic types".into()))
            }
            Expr::Subscript(input, index) => {
                let code = self.expr_type(input)?.0;
                use crate::pg_result::CatalogColumnType::{Name, NameArray};
                let element = if code == NameArray as u8 {
                    Name as u8
                } else {
                    numeric_array_element(code).ok_or_else(|| {
                        (
                            "0A000",
                            "subscript requires a numeric or name catalog array".into(),
                        )
                    })?
                };
                if !numeric_type(self.expr_type(index)?.0) && !matches!(**index, Expr::Null) {
                    return Err(("0A000", "array subscript requires an integer".into()));
                }
                Ok((element, 0))
            }
            Expr::Integer(_) => Ok((8, 0)),
            Expr::Boolean(_) => Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag)),
            Expr::Cast(inner, target) => {
                let (code, _) = self.expr_type(inner)?;
                if *target == CastType::Regproc
                    && code != crate::pg_result::CatalogColumnType::Regproc as u8
                    && !numeric_type(code)
                    && !textual_type(code)
                    && !matches!(**inner, Expr::Null)
                {
                    return Err(("0A000", "regproc requires a function name or OID".into()));
                }
                if *target == CastType::Xid
                    && !matches!(**inner, Expr::Null)
                    && !textual_type(code)
                    && code != crate::pg_result::CatalogColumnType::Xid as u8
                {
                    return Err(("42846", "cannot cast this catalog type to xid".into()));
                }
                if *target == CastType::Boolean && !matches!(**inner, Expr::Null) && code != 1 {
                    return Err((
                        "0A000",
                        "catalog boolean casts require boolean input".into(),
                    ));
                }
                if matches!(target, CastType::InternalChar | CastType::Char)
                    && !matches!(**inner, Expr::Null)
                    && !textual_type(code)
                {
                    return Err(("0A000", "catalog internal char casts require text".into()));
                }
                if matches!(
                    target,
                    CastType::Bigint | CastType::Integer | CastType::Smallint
                ) && code == 1
                {
                    return Err((
                        "0A000",
                        "boolean to bigint catalog casts are unsupported".into(),
                    ));
                }
                if matches!(target, CastType::IntArray | CastType::Int2Array)
                    && !matches!(**inner, Expr::Null)
                    && numeric_array_element(code).is_none()
                {
                    return Err(("0A000", "int[] requires a numeric catalog array".into()));
                }
                if matches!(
                    target,
                    CastType::OperatorName
                        | CastType::TypeName
                        | CastType::NamespaceName
                        | CastType::ProcedureName
                ) && !matches!(**inner, Expr::Null)
                    && !numeric_type(code)
                {
                    return Err((
                        "0A000",
                        "catalog object name conversions require an OID".into(),
                    ));
                }
                Ok((
                    match target {
                        CastType::Boolean => 1,
                        CastType::InternalChar => {
                            crate::pg_result::CatalogColumnType::InternalChar as u8
                        }
                        CastType::Char => crate::pg_result::CatalogColumnType::Char as u8,
                        CastType::Bigint => 8,
                        CastType::Integer => 3,
                        CastType::Smallint => 2,
                        CastType::Varchar => crate::pg_result::CatalogColumnType::Varchar as u8,
                        CastType::Text => 253,
                        CastType::Name => crate::pg_result::CatalogColumnType::Name as u8,
                        CastType::Oid => crate::pg_oid::OID_TYPE,
                        CastType::Xid => crate::pg_result::CatalogColumnType::Xid as u8,
                        CastType::Regclass => crate::pg_oid::REGCLASS_TYPE,
                        CastType::Regproc => crate::pg_result::CatalogColumnType::Regproc as u8,
                        // No native exclusion operators have a PG name mapping.
                        // The only supported regoper value is zero, displayed as '-'.
                        CastType::OperatorName
                        | CastType::TypeName
                        | CastType::NamespaceName
                        | CastType::ProcedureName => 253,
                        CastType::IntArray => crate::pg_result::CatalogColumnType::Int4Array as u8,
                        CastType::Int2Array => crate::pg_result::CatalogColumnType::Int2Array as u8,
                    },
                    if *target == CastType::Boolean {
                        astersql_parser_mysql::r#type::IsBooleanFlag
                    } else {
                        0
                    },
                ))
            }
            Expr::RecordField(record, field) => {
                if self.expr_type(record)?.0 != EXPANDED_INDEX_KEY {
                    return Err((
                        "42809",
                        "catalog field selection requires a supported record".into(),
                    ));
                }
                match field.as_str() {
                    "x" => Ok((2, 0)),
                    "n" => Ok((3, 0)),
                    _ => Err(("42703", format!("catalog record has no field {field}"))),
                }
            }
            Expr::Call(path, args) => {
                if let Some((input, _)) = expand_index_key(expr) {
                    return if self.expr_type(input)?.0
                        == crate::pg_result::CatalogColumnType::Int2Vector as u8
                    {
                        Ok((EXPANDED_INDEX_KEY, 0))
                    } else {
                        Err((
                            "42883",
                            "_pg_expandarray requires a catalog int2vector".into(),
                        ))
                    };
                }
                let name = match path.as_slice() {
                    [name] => name.as_str(),
                    [catalog, name] if catalog == "pg_catalog" => name.as_str(),
                    _ => return Err(("0A000", "unsupported function qualification".into())),
                };
                for arg in args {
                    self.expr_type(arg)?;
                }
                match (name, args.as_slice()) {
                    (
                        "pg_has_role"
                        | "has_database_privilege"
                        | "has_schema_privilege"
                        | "has_function_privilege"
                        | "has_type_privilege"
                        | "has_sequence_privilege"
                        | "has_table_privilege"
                        | "has_any_column_privilege"
                        | "has_column_privilege",
                        values,
                    ) if (if name == "has_column_privilege" {
                        matches!(values.len(), 3 | 4)
                    } else {
                        matches!(values.len(), 2 | 3)
                    }) && values.iter().all(|v| {
                        matches!(v, Expr::Null)
                            || self
                                .expr_type(v)
                                .is_ok_and(|(t, _)| textual_type(t) || numeric_type(t))
                    }) =>
                    {
                        Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
                    }
                    (
                        "pg_table_is_visible" | "pg_type_is_visible" | "pg_function_is_visible",
                        [oid],
                    ) if matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0) => {
                        Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
                    }
                    (
                        "pg_table_is_visible" | "pg_type_is_visible" | "pg_function_is_visible",
                        _,
                    ) => Err((
                        "42883",
                        format!("function {name} with these arguments does not exist"),
                    )),
                    ("obj_description" | "shobj_description", [oid, catalog])
                        if (matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0))
                            && (matches!(catalog, Expr::Null)
                                || textual_type(self.expr_type(catalog)?.0)) =>
                    {
                        Ok((253, 0))
                    }
                    ("col_description", [oid, column])
                        if (matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0))
                            && (matches!(column, Expr::Null)
                                || matches!(self.expr_type(column)?.0, 2 | 3)
                                || matches!(column, Expr::Integer(n) if i32::try_from(*n).is_ok())) =>
                    {
                        Ok((253, 0))
                    }
                    ("to_regclass", [arg])
                        if matches!(arg, Expr::Null) || textual_type(self.expr_type(arg)?.0) =>
                    {
                        Ok((crate::pg_oid::REGCLASS_TYPE, 0))
                    }
                    ("session_user" | "current_user" | "current_role", []) => {
                        Ok((astersql_parser_mysql::r#type::TypePgName, 0))
                    }
                    ("pg_get_serial_sequence", [a, b])
                        if [a, b].iter().all(|arg| {
                            matches!(arg, Expr::Null)
                                || self
                                    .expr_type(arg)
                                    .is_ok_and(|(code, _)| textual_type(code))
                        }) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_is_in_recovery", []) => {
                        Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
                    }
                    ("txid_current", []) => Ok((8, 0)),
                    ("chr", [arg])
                        if numeric_type(self.expr_type(arg)?.0) || matches!(arg, Expr::Null) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_indexam_has_property", [oid, property])
                        if (numeric_type(self.expr_type(oid)?.0) || matches!(oid, Expr::Null))
                            && matches!(property,Expr::Text(s) if s=="can_order") =>
                    {
                        Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
                    }
                    ("unnest", [input]) => numeric_array_element(self.expr_type(input)?.0)
                        .map(|code| (code, 0))
                        .ok_or_else(|| ("0A000", "unnest requires a numeric catalog array".into())),
                    ("btrim", [input, characters])
                        if [input, characters].into_iter().all(|arg| {
                            matches!(arg, Expr::Null)
                                || self
                                    .expr_type(arg)
                                    .is_ok_and(|(code, _)| textual_type(code))
                        }) =>
                    {
                        Ok((253, 0))
                    }
                    ("nullif", [left, right]) => {
                        let left_type = self.expr_type(left)?;
                        let right_type = self.expr_type(right)?.0;
                        if left_type.0 != right_type
                            && !matches!(right, Expr::Null)
                            && !matches!(left, Expr::Null)
                            && !(textual_type(left_type.0) && textual_type(right_type))
                        {
                            return Err(("0A000", "incompatible catalog NULLIF types".into()));
                        }
                        Ok(left_type)
                    }
                    ("current_database" | "current_catalog", []) => {
                        Ok((crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("current_schemas", [arg])
                        if matches!(arg, Expr::Null) || self.expr_type(arg)?.0 == 1 =>
                    {
                        Ok((crate::pg_result::CatalogColumnType::NameArray as u8, 0))
                    }
                    ("current_schema", []) => {
                        Ok((crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_partition_ancestors", [arg])
                        if matches!(arg, Expr::Null | Expr::Text(_))
                            || numeric_type(self.expr_type(arg)?.0) =>
                    {
                        Ok((crate::pg_oid::REGCLASS_TYPE, 0))
                    }
                    ("pg_relation_is_publishable" | "pg_get_statisticsobjdef_columns", [arg])
                        if matches!(arg, Expr::Null | Expr::Text(_))
                            || numeric_type(self.expr_type(arg)?.0) =>
                    {
                        Ok(if name == "pg_relation_is_publishable" {
                            (1, astersql_parser_mysql::r#type::IsBooleanFlag)
                        } else {
                            (253, 0)
                        })
                    }
                    ("generate_series", [start, end])
                        if [start, end].iter().all(|arg| {
                            matches!(arg, Expr::Null)
                                || self
                                    .expr_type(arg)
                                    .is_ok_and(|(code, _)| numeric_type(code))
                        }) =>
                    {
                        Ok((3, 0))
                    }
                    ("string_agg", [input, delimiter])
                        if !has_aggregate(input)
                            && !has_aggregate(delimiter)
                            && textual_type(self.expr_type(input)?.0)
                            && textual_type(self.expr_type(delimiter)?.0) =>
                    {
                        Ok((253, 0))
                    }
                    ("array_upper", [array, dimension])
                        if {
                            let code = self.expr_type(array)?.0;
                            (numeric_array_element(code).is_some()
                                || code == crate::pg_result::CatalogColumnType::NameArray as u8)
                                && numeric_type(self.expr_type(dimension)?.0)
                        } =>
                    {
                        Ok((3, 0))
                    }
                    ("pg_encoding_to_char", [arg])
                        if self.expr_type(arg)?.0 == 3
                            || matches!(arg, Expr::Integer(_) | Expr::Null) =>
                    {
                        Ok((crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("array_length", [array, dimension])
                        if catalog_text_array(self.expr_type(array)?.0)
                            && numeric_type(self.expr_type(dimension)?.0) =>
                    {
                        Ok((3, 0))
                    }
                    ("array_to_string", [array, delimiter])
                        if catalog_text_array(self.expr_type(array)?.0)
                            && textual_type(self.expr_type(delimiter)?.0) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_get_userbyid", [arg])
                        if matches!(arg, Expr::Null) || numeric_type(self.expr_type(arg)?.0) =>
                    {
                        Ok((crate::pg_result::CatalogColumnType::Name as u8, 0))
                    }
                    ("pg_get_function_arg_default", [oid, index])
                        if (matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0))
                            && (matches!(index, Expr::Null)
                                || numeric_type(self.expr_type(index)?.0)) =>
                    {
                        Ok((253, 0))
                    }
                    (name, [oid])
                        if name != "pg_get_function_arg_default"
                            && FUNCTION_INTROSPECTION
                                .iter()
                                .any(|function| function.name == name)
                            && (matches!(oid, Expr::Null)
                                || numeric_type(self.expr_type(oid)?.0)) =>
                    {
                        Ok((253, 0))
                    }
                    (
                        "pg_get_partkeydef"
                        | "pg_get_indexdef"
                        | "pg_get_constraintdef"
                        | "pg_get_viewdef",
                        [oid],
                    ) if matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0) => {
                        Ok((253, 0))
                    }
                    ("pg_get_viewdef", [arg])
                        if matches!(arg, Expr::Null)
                            || matches!(self.expr_type(arg)?.0, 253 | 254 | 15) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_get_viewdef", [arg, option])
                        if (matches!(arg, Expr::Null)
                            || numeric_type(self.expr_type(arg)?.0)
                            || matches!(self.expr_type(arg)?.0, 253 | 254 | 15))
                            && (matches!(option, Expr::Null)
                                || self.expr_type(option)?.0 == 1
                                || (self.expr_type(option)?.0 == 3
                                    || matches!(option, Expr::Integer(n) if i32::try_from(*n).is_ok()))
                                    && (matches!(arg, Expr::Null)
                                        || numeric_type(self.expr_type(arg)?.0))) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_get_constraintdef", [oid, pretty])
                        if (matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0))
                            && (matches!(pretty, Expr::Null) || self.expr_type(pretty)?.0 == 1) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_get_indexdef", [oid, position, pretty])
                        if (matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0))
                            && (matches!(position, Expr::Null)
                                || numeric_type(self.expr_type(position)?.0))
                            && (matches!(pretty, Expr::Null) || self.expr_type(pretty)?.0 == 1) =>
                    {
                        Ok((253, 0))
                    }
                    ("format_type", [oid, modifier])
                        if (matches!(oid, Expr::Null) || numeric_type(self.expr_type(oid)?.0))
                            && (matches!(modifier, Expr::Null)
                                || numeric_type(self.expr_type(modifier)?.0)) =>
                    {
                        Ok((253, 0))
                    }
                    ("translate" | "replace", [text, from, to])
                        if [text, from, to].iter().all(|arg| {
                            matches!(**arg, Expr::Null)
                                || self
                                    .expr_type(arg)
                                    .is_ok_and(|(code, _)| textual_type(code))
                        }) =>
                    {
                        Ok((253, 0))
                    }
                    ("pg_get_expr", [expression, relation] | [expression, relation, _])
                        if (matches!(expression, Expr::Null)
                            || self.expr_type(expression)?.0
                                == crate::pg_result::CatalogColumnType::PgNodeTree as u8)
                            && (matches!(relation, Expr::Null)
                                || numeric_type(self.expr_type(relation)?.0))
                            && (args.len() == 2
                                || matches!(args[2], Expr::Null)
                                || self.expr_type(&args[2])?.0 == 1) =>
                    {
                        Ok((253, 0))
                    }
                    ("age", [arg])
                        if self.expr_type(arg)?.0
                            == crate::pg_result::CatalogColumnType::Xid as u8 =>
                    {
                        Ok((3, 0))
                    }
                    ("age", [Expr::Null]) => {
                        Err(("42725", "function age(unknown) is not unique".into()))
                    }
                    ("age", _) => Err((
                        "42883",
                        "function age with these argument types does not exist".into(),
                    )),
                    _ => Err(("0A000", "unsupported catalog function or arguments".into())),
                }
            }
            Expr::Regex(value, pattern) | Expr::Like(value, pattern) => {
                for input in [value, pattern] {
                    if !matches!(**input, Expr::Null) && !textual_type(self.expr_type(input)?.0) {
                        return Err(("0A000", "catalog pattern matching requires text".into()));
                    }
                }
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::Equal(left, right) | Expr::Compare(left, _, right) => {
                let left_type = self.expr_type(left)?.0;
                let right_type = self.expr_type(right)?.0;
                if matches!(expr, Expr::Equal(_, _))
                    && (self.oid_literal_pair(left, right)?.is_some()
                        || self.oid_array_literal(left, right)?.is_some())
                {
                    return Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag));
                }
                if !matches!(**left, Expr::Null)
                    && !matches!(**right, Expr::Null)
                    && left_type != right_type
                    && !(numeric_type(left_type) && numeric_type(right_type))
                    && !(textual_type(left_type) && textual_type(right_type))
                {
                    return Err(("0A000", "incompatible catalog equality types".into()));
                }
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::And(left, right) | Expr::Or(left, right) => {
                if (self.expr_type(left)?.0 != 1 && !matches!(**left, Expr::Null))
                    || (self.expr_type(right)?.0 != 1 && !matches!(**right, Expr::Null))
                {
                    return Err((
                        "0A000",
                        "catalog logical operators require predicates".into(),
                    ));
                }
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::InSubquery(inner, select) => {
                if select.projections.len() != 1 {
                    return Err((
                        "0A000",
                        "catalog IN subqueries require exactly one column".into(),
                    ));
                }
                let query = self.nested((**select).clone());
                query.validate()?;
                let left = self.expr_type(inner)?.0;
                let projection = &select.projections[0].expr;
                let right = query.expr_type(projection)?.0;
                if !matches!(**inner, Expr::Null)
                    && !matches!(projection, Expr::Null)
                    && left != right
                    && !(numeric_type(left) && numeric_type(right))
                    && !(textual_type(left) && textual_type(right))
                {
                    return Err(("0A000", "incompatible catalog IN subquery types".into()));
                }
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::In(inner, values) => {
                for value in values {
                    self.expr_type(&Expr::Equal(inner.clone(), Box::new(value.clone())))?;
                }
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::Not(inner) => {
                if self.expr_type(inner)?.0 != 1 && !matches!(**inner, Expr::Null) {
                    return Err(("0A000", "catalog NOT requires a predicate".into()));
                }
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::NotNull(inner) | Expr::IsNull(inner) => {
                self.expr_type(inner)?;
                Ok((1, astersql_parser_mysql::r#type::IsBooleanFlag))
            }
            Expr::Case { condition, yes, no } => {
                if self.expr_type(condition)?.0 != 1 {
                    return Err(("0A000", "unsupported CASE condition".into()));
                }
                // Integer constants choose the PostgreSQL int4 type in CASE,
                // while explicitly typed branches retain their resolved types.
                let branch_type = |branch: &Expr| match branch {
                    Expr::Integer(value) if i32::try_from(*value).is_ok() => Ok((3, 0)),
                    _ => self.expr_type(branch),
                };
                let yes_type = branch_type(yes)?;
                let no_type = branch_type(no)?;
                if matches!(**yes, Expr::Null) {
                    return Ok(no_type);
                }
                if matches!(**no, Expr::Null) {
                    return Ok(yes_type);
                }
                let yes = yes_type;
                let no = no_type;
                if yes == no {
                    Ok(yes)
                } else if numeric_type(yes.0) && numeric_type(no.0) {
                    // Source aggregate metadata mixes zero with an OID. Both
                    // branches store signed integers, as in UNION promotion.
                    Ok((8, 0))
                } else {
                    Err(("0A000", "unsupported CASE types".into()))
                }
            }
        }
    }
    /// The lookup runs after result description, unlike regclass literal binding.
    pub(crate) fn describes_identity_lookup_error(&self) -> bool {
        self.select.projections.iter().any(|projection| {
            matches!(&projection.expr, Expr::Call(path, _) if path.last().is_some_and(|name| name == "pg_get_serial_sequence"))
        })
    }

    pub(crate) fn metadata(&self) -> PreparedMetadata {
        let fields = self
            .select
            .projections
            .iter()
            .map(|projection| {
                let (code, flags) = self
                    .expr_type(&projection.expr)
                    .expect("validated catalog expression");
                (projection.name.as_str(), code, flags)
            })
            .collect::<Vec<_>>();
        let columns = fields
            .iter()
            .map(|(name, code, flags)| ColumnInfo {
                schema: String::new(),
                table: String::new(),
                org_table: String::new(),
                name: (*name).into(),
                org_name: String::new(),
                charset: 45,
                column_length: 64,
                column_type: *code,
                flags: *flags as u16,
                decimals: 0,
                default_value: None,
            })
            .collect();
        let native_types = fields
            .into_iter()
            .map(|(_, code, flags)| NativeType {
                code,
                flags,
                length: if code == crate::pg_result::CatalogColumnType::YesOrNo as u8 {
                    3
                } else if code == crate::pg_result::CatalogColumnType::Varchar as u8
                    || code == crate::pg_result::CatalogColumnType::VarcharArray as u8
                {
                    -1
                } else {
                    64
                },
                decimal: if code == astersql_parser_mysql::r#type::TypePgTimestampTz {
                    -1
                } else {
                    0
                },
                postgresql_text_oid: None,
                postgresql_array_element: None,
                postgresql_record_fields: (code == EXPANDED_INDEX_KEY).then(|| {
                    [21, 23]
                        .into_iter()
                        .map(|oid| astersql_session::runtime::PostgreSQLRecordField {
                            oid,
                            fields: None,
                        })
                        .collect()
                }),
            })
            .collect();
        // Catalog statement identity belongs to the PG statement name, not an
        // engine prepared statement. No backend handle is allocated or closed.
        PreparedMetadata {
            execution_native_types: Vec::new(),
            catalog_column_origins: self
                .select
                .projections
                .iter()
                .map(|projection| self.catalog_origin(&projection.expr))
                .collect(),
            column_origins: self
                .select
                .projections
                .iter()
                .map(|projection| {
                    if !self.select.unions.is_empty() {
                        return None;
                    }
                    let Expr::Column(path) = &projection.expr else {
                        return None;
                    };
                    let (slot, _, _) = self.column(path).ok()?;
                    let relation = self.relations().nth(slot / CATALOG_ROW_WIDTH)?;
                    if !matches!(
                        relation.name.as_str(),
                        "information_schema.schemata"
                            | "information_schema.tables"
                            | "information_schema.views"
                            | "information_schema.columns"
                            | "information_schema.table_constraints"
                            | "information_schema.key_column_usage"
                            | "information_schema.referential_constraints"
                            | "information_schema.constraint_column_usage"
                    ) {
                        return None;
                    }
                    Some(astersql_session::runtime::ConcreteColumnOrigin {
                        table_id: self.standard_view_id?[match relation.name.as_str() {
                            "information_schema.tables" => 1,
                            "information_schema.views" => 2,
                            "information_schema.columns" => 3,
                            "information_schema.table_constraints" => 4,
                            "information_schema.key_column_usage" => 5,
                            "information_schema.referential_constraints" => 6,
                            "information_schema.constraint_column_usage" => 7,
                            _ => 0,
                        }],
                        attribute_number: (slot % CATALOG_ROW_WIDTH + 1) as i16,
                    })
                })
                .collect(),
            parameter_cast_oids: Vec::new(),
            statement_id: 0,
            parameter_count: self.parameter_oids.len(),
            columns,
            native_types,
        }
    }
    fn catalog_origin(&self, expr: &Expr) -> Option<(u32, i16)> {
        if !self.select.unions.is_empty() {
            return None;
        }
        let Expr::Column(path) = expr else {
            return None;
        };
        let (slot, _, _) = self.column(path).ok()?;
        let relation = self.relations().nth(slot / CATALOG_ROW_WIDTH)?;
        if let Some(id) = relation.cte_id {
            return self.cte_columns[&id][slot % CATALOG_ROW_WIDTH].catalog_origin;
        }
        // These are PostgreSQL catalog attribute numbers, not the
        // compact row slots used internally by the catalog evaluator.
        let local_slot = slot % CATALOG_ROW_WIDTH;
        let attribute = match (relation.name.as_str(), local_slot) {
            ("pg_namespace", 1)
            | ("pg_class", 1 | CLASS_RELTUPLES | CLASS_RELPAGES)
            | ("pg_description", 2)
            | ("pg_settings" | "pg_indexes", _) => {
                SYSTEM_CATALOG_ATTRIBUTES
                    .iter()
                    .find(|column| column.relation == relation.name && column.slot == local_slot)?
                    .attribute
            }
            ("pg_proc", slot) => [
                1, 2, 3, 10, 5, 26, 23, 22, 20, 21, 24, 8, 19, 14, 15, 13, 11, 29, 6, 4, 7, 12, 16,
                -2, 30, 17, 18,
            ][slot],
            ("pg_type", 0) => 1,
            ("pg_type", 1) => 2,
            ("pg_type", 2) => 3,
            ("pg_type", 3) => 7,
            ("pg_type", 4) => 8,
            ("pg_type", 5) => 12,
            ("pg_type", 6) => 26,
            ("pg_type", 7) => 27,
            ("pg_type", 8) => 28,
            ("pg_type", 9) => 31,
            ("pg_type", 10) => 25,
            ("pg_type", 11) => 4,
            ("pg_type", 12) => 14,
            ("pg_type", 13) => 10,
            ("pg_type", 16) => 15,
            ("pg_type", 17) => 11,
            ("pg_type", 18) => 5,
            ("pg_type", 19) => 6,
            ("pg_type", 20) => 32,
            ("pg_attribute", 1) => 5,
            ("pg_attribute", 2) => 2,
            ("pg_attribute", 4) => 6,
            ("pg_attribute", 5) => 7,
            ("pg_attribute", 7) => 17,
            ("pg_attribute", 10) => 16,
            ("pg_attribute", 11) => 24,
            ("pg_attribute", 14) => 22,
            ("pg_attribute", 16) => 4,
            ("pg_description", 6) => 1,
            ("pg_description", 7) => 2,
            ("pg_description", 9) => 3,
            ("pg_shdescription", 6) => 1,
            ("pg_shdescription", 7) => 2,
            ("pg_shdescription", 2) => 3,
            ("pg_authid", 0) => 1,
            ("pg_authid", 1) => 2,
            ("pg_database", 0) => 1,
            ("pg_database", 1) => 2,
            ("pg_database", 5) => 3,
            ("pg_database", 6) => 18,
            ("pg_database", 3) => 6,
            ("pg_database", 4) => 7,
            ("pg_namespace", 0) => 1,
            ("pg_namespace", 5) => 3,
            ("pg_namespace", 6) => 4,
            ("pg_namespace", 8)
            | ("pg_class", 4)
            | ("pg_attribute", 13)
            | ("pg_constraint", 16) => -2,
            ("pg_constraint", 0) => 1,
            ("pg_constraint", 1) => 2,
            ("pg_constraint", 2) => 4,
            ("pg_constraint", 3) => 9,
            ("pg_constraint", 4) => 3,
            ("pg_constraint", 6) => 11,
            ("pg_constraint", 5) => 21,
            ("pg_constraint", 7) => 13,
            ("pg_constraint", 8) => 22,
            ("pg_constraint", 9) => 14,
            ("pg_constraint", 10) => 15,
            ("pg_constraint", 22) => 16,
            ("pg_constraint", 11) => 5,
            ("pg_constraint", 12) => 6,
            ("pg_constraint", 23) => 8,
            ("pg_constraint", 24) => 7,
            ("pg_constraint", 25) => 17,
            ("pg_constraint", 26) => 18,
            ("pg_constraint", 27) => 12,
            ("pg_constraint", 28) => 10,
            ("pg_constraint", 29) => 20,
            ("pg_constraint", 30) => 26,
            ("pg_constraint", 31) => 23,
            ("pg_constraint", 32) => 24,
            ("pg_constraint", 33) => 25,
            ("pg_constraint", 13) => 19,
            ("pg_constraint", 15) => 27,
            ("pg_operator", 0) => 8,
            ("pg_operator", 1) => 9,
            ("pg_operator", 2) => 10,
            ("pg_operator", 3) => 3,
            ("pg_operator", 4) => 1,
            ("pg_operator", 6) => 2,
            ("pg_operator", 7) => 5,
            ("pg_index", 0) => 1,
            ("pg_index", 1) => 2,
            ("pg_index", 2) => 3,
            ("pg_index", 3) => 4,
            ("pg_index", 4) => 5,
            ("pg_index", 5) => 7,
            ("pg_index", 6) => 6,
            ("pg_index", 13) => 11,
            ("pg_index", 14) => 13,
            ("pg_index", 7) => 16,
            ("pg_index", 8) => 19,
            ("pg_index", 10) => 17,
            ("pg_index", 9) => 18,
            ("pg_index", 11) => 20,
            ("pg_index", 12) => 21,
            ("pg_index", 15) => 8,
            ("pg_index", 16) => 9,
            ("pg_index", 17) => 10,
            ("pg_index", 18) => 12,
            ("pg_index", 19) => 14,
            ("pg_index", 20) => 15,
            ("pg_amop", slot) if slot <= 8 => [1, 5, 7, 9, 2, 3, 4, 6, 8][slot],
            ("pg_amproc", slot) if slot <= 5 => [1, 5, 6, 3, 4, 2][slot],
            ("pg_opfamily", 0) => 1,
            ("pg_opfamily", slot) if (2..=5).contains(&slot) => [3, 2, 5, 4][slot - 2],
            ("pg_opclass", 0) => 1,
            ("pg_opclass", 1) => 2,
            ("pg_opclass", 3) => 3,
            ("pg_opclass", 4) => 7,
            ("pg_opclass", 5) => 9,
            ("pg_opclass", 6) => 8,
            ("pg_opclass", 7) => 6,
            ("pg_opclass", 8) => 5,
            ("pg_opclass", 9) => 4,
            ("pg_attribute", 0) => 1,
            ("pg_sequence", 0) => 1,
            ("pg_sequence", 1) => 2,
            ("pg_attribute", 3) => 3,
            ("pg_attribute", 6) => 12,
            ("pg_attribute", 9) => 15,
            ("pg_attribute", 12) => 13,
            ("pg_attribute", 15) => 19,
            ("pg_type", 21) => 30,
            ("pg_type", 22) => 16,
            ("pg_attrdef", 0) => 2,
            ("pg_attrdef", 1) => 3,
            ("pg_attrdef", 2) => 4,
            ("pg_attrdef", 3) => 1,
            ("pg_sequence", 2) => 3,
            ("pg_sequence", 3) => 4,
            ("pg_sequence", 4) => 6,
            ("pg_sequence", 5) => 5,
            ("pg_sequence", 6) => 7,
            ("pg_sequence", 7) => 8,
            ("pg_depend", 0) => 1,
            ("pg_depend", 1) => 2,
            ("pg_depend", 6) => 3,
            ("pg_depend", 2) => 4,
            ("pg_depend", 3) => 5,
            ("pg_depend", 4) => 6,
            ("pg_depend", 5) => 7,
            ("pg_class", 0) => 1,
            ("pg_class", 2) => 3,
            ("pg_class", 3) => 18,
            ("pg_class", 11) => 6,
            ("pg_class", 13) => 32,
            ("pg_class", CLASS_RELOPTIONS) => 33,
            ("pg_database", 10) => 4,
            ("pg_database", 11) => 5,
            ("pg_database", slot @ 12..=15) => (slot + 1) as i16,
            ("pg_am", slot @ 0..=3) => (slot + 1) as i16,
            (
                "pg_inherits"
                | "pg_statistic_ext"
                | "pg_publication"
                | "pg_publication_rel"
                | "pg_publication_namespace",
                slot,
            ) => (slot + 1) as i16,
            ("pg_class", 14) => 9,
            ("pg_class", 15) => 7,
            ("pg_class", 7) => 17,
            ("pg_class", 8) => 28,
            ("pg_class", slot @ 16..=25) => [20, 15, 21, 22, 24, 25, 14, 5, 27, 33][slot - 16],
            ("pg_foreign_data_wrapper", slot) if slot <= 6 => (slot + 1) as i16,
            ("pg_foreign_server", slot) if slot <= 7 => (slot + 1) as i16,
            ("pg_foreign_table", slot) if slot <= 2 => (slot + 1) as i16,
            ("pg_rewrite", slot) if slot < 8 => [1, 3, 2, 4, 5, 6, 7, 8][slot],
            ("pg_collation", 0) => 1,
            ("pg_collation", slot) if (2..=10).contains(&slot) => {
                [2, 8, 9, 4, 3, 5, 6, 7, 10][slot - 2]
            }
            ("pg_trigger", slot @ (0 | 1)) => (slot + 1) as i16,
            ("pg_trigger", 2) => 4,
            ("pg_trigger", 3) => 5,
            ("pg_trigger", 4) => 8,
            ("pg_policy", 0) => 1,
            ("pg_policy", slot @ (2 | 3)) => slot as i16,
            ("pg_policy", 4) => 5,
            ("pg_policy", 5) => 6,
            ("pg_policy", 6) => 4,
            ("pg_policy", slot @ (7 | 8)) => slot as i16,
            ("pg_tablespace", 0) => 1,
            ("pg_tablespace", 1) => 2,
            ("pg_tablespace", 5) => 3,
            ("pg_tablespace", 8) => 4,
            ("pg_tablespace", 10) => 5,
            _ => return None,
        };
        let oid = crate::pg_oid::SYSTEM_RELATIONS
            .iter()
            .find(|(name, _)| *name == relation.name)?
            .1;
        Some((oid, attribute))
    }
    fn relations(&self) -> impl Iterator<Item = &pg_catalog_query::Relation> {
        std::iter::once(&self.select.from)
            .chain(self.select.joins.iter().map(|join| &join.relation))
    }
    pub(crate) fn execute(
        &self,
        context: &dyn TiDBContext,
        cancel: &CancellationToken,
    ) -> ConnResult<QueryResult> {
        check_catalog_cancel(cancel)?;
        if self.parameter_values.len() != self.parameter_oids.len() {
            return Err(ConnError::Session("unbound PG catalog parameters".into()));
        }
        let metadata = self.metadata();
        let snapshot = context.schema_snapshot();
        let current = context.execute_query("SELECT DATABASE()", false, cancel)?;
        let database = match current
            .first()
            .and_then(|r| r.rows.first())
            .and_then(|r| r.first())
        {
            Some(Value::Text(name)) => name.clone(),
            _ => String::new(),
        };
        let mut execution = Execution {
            context,
            cancel,
            snapshot,
            database,
            database_facts: Default::default(),
            database_role_names: Default::default(),
            table_privileges: Default::default(),
            role_facts: Default::default(),
            type_namespaces: Default::default(),
            function_privileges: Default::default(),
            session_identity: Default::default(),
            pg_xid: Default::default(),
            pg_age_reference: Default::default(),
            providers: Default::default(),
            index_entry_counts: Default::default(),
            ctes: Default::default(),
            materialized: std::cell::Cell::new(0),
            work: std::cell::Cell::new(0),
            regex: astersql_expression::RegexpEngine::with_constants(false, true, true),
            regex_patterns: Default::default(),
        };
        let rows = self.execute_select(&mut execution, true)?;
        #[cfg(test)]
        crate::pg_catalog_test::pause_before_catalog_result(&execution.database);
        // Final row assembly can finish after the last in-flight cancel check.
        check_catalog_cancel(cancel)?;
        Ok(QueryResult {
            catalog_column_origins: metadata.catalog_column_origins,
            column_origins: metadata.column_origins,
            columns: metadata.columns,
            native_types: metadata.native_types,
            rows,
            state: context.state(),
            response_lifecycle: None,
            result_set: None,
        })
    }
    fn execute_select(
        &self,
        execution: &Execution<'_>,
        display: bool,
    ) -> ConnResult<Vec<Vec<Value>>> {
        check_catalog_cancel(execution.cancel)?;
        for cte in &self.select.ctes {
            if !execution.ctes.borrow().contains_key(&cte.id) {
                let rows = self
                    .nested(cte.query.clone())
                    .execute_select(execution, false)?;
                let mut rows = rows;
                for row in &mut rows {
                    row.resize(CATALOG_ROW_WIDTH, Value::Null);
                }
                let rows = execution.materialize(rows)?;
                execution.ctes.borrow_mut().insert(cte.id, rows);
            }
        }
        let mut query = self.clone();
        visit_select_exprs(&mut query.select, &mut |expr| {
            if let Expr::InSubquery(inner, select) = expr {
                let rows = self
                    .nested((**select).clone())
                    .execute_select(execution, false)?;
                let rows = execution.materialize(rows)?;
                let code = self
                    .nested((**select).clone())
                    .expr_type(&select.projections[0].expr)
                    .expect("validated subquery")
                    .0;
                let values = rows
                    .iter()
                    .map(|row| match &row[0] {
                        Value::Null => Expr::Null,
                        Value::Signed(n) => Expr::Integer(*n),
                        Value::Text(s) if code == 1 => Expr::Boolean(s == "true"),
                        Value::Text(s) => Expr::Text(s.clone()),
                        _ => unreachable!("catalog scalar type"),
                    })
                    .collect();
                *expr = Expr::In(inner.clone(), values);
            }
            Ok(())
        })?;
        if query.select.unions.is_empty() {
            return query.execute_rows(execution, display);
        }
        let unions = std::mem::take(&mut query.select.unions);
        let order = std::mem::take(&mut query.select.order);
        let limit = query.select.limit.take();
        let mut rows = query.execute_rows(execution, display)?;
        for (all, arm) in unions {
            let arm_rows = self.nested(arm).execute_select(execution, display)?;
            rows.extend(arm_rows);
            if rows.len() > MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
            if !all {
                rows = distinct_rows(rows, execution)?;
            }
        }
        let mut keys = Vec::new();
        for ordering in &order {
            let expression = self
                .order_expr(&ordering.expr)
                .expect("validated UNION order");
            let index = self
                .select
                .projections
                .iter()
                .position(|p| &p.expr == expression)
                .ok_or_else(|| {
                    ConnError::Session("UNION ORDER BY requires an output column".into())
                })?;
            keys.push(index);
        }
        rows.sort_by(|a, b| {
            compare_keys(
                &keys.iter().map(|i| a[*i].clone()).collect::<Vec<_>>(),
                &keys.iter().map(|i| b[*i].clone()).collect::<Vec<_>>(),
                &order,
            )
        });
        check_catalog_cancel(execution.cancel)?;
        rows.truncate(limit.unwrap_or(usize::MAX));
        Ok(rows)
    }
    // Restrict database/namespace/relation owner lookups before JOIN reads their owner.
    // Unrelated legacy objects must not reject an explicitly selected object.
    // Only a base-relation identity equality (or an AND conjunct) is safe here;
    // keep the full WHERE evaluation after joins, including NULL-extension.
    fn base_identity_filter<'a>(&self, expr: &'a Expr) -> Option<&'a Expr> {
        let identity = |expr: &Expr| {
            matches!(expr, Expr::Column(path)
            if self.column(path).is_ok_and(|(slot, code, _)| {
                slot == 1 || (slot == 0 && code == crate::pg_oid::OID_TYPE)
            }))
        };
        let literal = |expr: &Expr| match expr {
            Expr::Text(_) | Expr::Integer(_) | Expr::Null | Expr::Parameter(_) => true,
            Expr::TypedLiteral(inner, _, _) => matches!(
                inner.as_ref(),
                Expr::Text(_) | Expr::Integer(_) | Expr::Null
            ),
            _ => false,
        };
        match expr {
            Expr::Equal(left, right)
                if (identity(left) && literal(right)) || (literal(left) && identity(right)) =>
            {
                Some(expr)
            }
            Expr::Regex(left, right) if identity(left) && literal(right) => Some(expr),
            Expr::And(left, right) => self
                .base_identity_filter(left)
                .or_else(|| self.base_identity_filter(right)),
            _ => None,
        }
    }
    // Only object identity conjuncts may restrict the source capability check.
    // Never use arbitrary predicates (including constant false) to certify unknown options.
    fn reloptions_identity_filter(&self, expr: &Expr) -> Option<Expr> {
        let identity = |expr: &Expr| {
            matches!(expr, Expr::Column(path) if self.column(path).is_ok_and(|(slot, _, _)| {
                slot % CATALOG_ROW_WIDTH <= 3
                    && self.relations().nth(slot / CATALOG_ROW_WIDTH)
                        .is_some_and(|r| r.cte_id.is_none() && r.name == "pg_class")
            }))
        };
        fn literal(expr: &Expr) -> bool {
            match expr {
                Expr::Text(_) | Expr::Integer(_) | Expr::Null | Expr::Parameter(_) => true,
                Expr::TypedLiteral(inner, _, _)
                | Expr::Cast(
                    inner,
                    CastType::Oid
                    | CastType::Bigint
                    | CastType::Name
                    | CastType::Varchar
                    | CastType::Text,
                ) => literal(inner),
                _ => false,
            }
        }
        match expr {
            Expr::Equal(left, right)
                if (identity(left) && literal(right)) || (literal(left) && identity(right)) =>
            {
                Some(expr.clone())
            }
            Expr::In(left, values) if identity(left) && values.iter().all(literal) => {
                Some(expr.clone())
            }
            Expr::And(left, right) => match (
                self.reloptions_identity_filter(left),
                self.reloptions_identity_filter(right),
            ) {
                (Some(left), Some(right)) => Some(Expr::And(Box::new(left), Box::new(right))),
                (left, right) => left.or(right),
            },
            _ => None,
        }
    }
    fn series_rows(
        &self,
        scope: &Self,
        expr: &Expr,
        row: &[Value],
        execution: &Execution<'_>,
    ) -> ConnResult<Vec<Vec<Value>>> {
        let Expr::Call(_, args) = expr else {
            unreachable!("validated series")
        };
        let (Value::Signed(start), Value::Signed(end)) = (
            scope.evaluate(&args[0], row, execution)?,
            scope.evaluate(&args[1], row, execution)?,
        ) else {
            return Ok(Vec::new());
        };
        let start = i32::try_from(start).map_err(|_| ConnError::UnsupportedCommand(0))?;
        let end = i32::try_from(end).map_err(|_| ConnError::UnsupportedCommand(0))?;
        let mut rows = Vec::new();
        for value in start..=end {
            execution.comparison()?;
            if rows.len() >= MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
            let mut generated = vec![Value::Null; CATALOG_ROW_WIDTH];
            generated[0] = Value::Signed(i64::from(value));
            rows.push(generated);
        }
        Ok(rows)
    }

    fn execute_rows(
        &self,
        execution: &Execution<'_>,
        display: bool,
    ) -> ConnResult<Vec<Vec<Value>>> {
        // CTE rows have the same fixed slots as providers, but distinct IDs.
        let mut providers = Vec::new();
        for relation in self.relations() {
            check_catalog_cancel(execution.cancel)?;
            if let Some(function) = &relation.function {
                if relation.name == "generate_series" && !providers.is_empty() {
                    let rows = self.series_rows(self, &function.expr, &[], execution)?;
                    providers.push(execution.materialize(rows)?);
                } else {
                    providers.push(std::sync::Arc::new(Vec::new()));
                }
            } else if let Some(id) = relation.cte_id {
                providers.push(execution.ctes.borrow()[&id].clone());
            } else {
                if !execution.providers.borrow().contains_key(&relation.name) {
                    let mut rows = self.provider_rows(
                        &relation.name,
                        execution.context,
                        execution.snapshot.as_ref(),
                        &execution.database,
                        execution.cancel,
                        execution,
                    )?;
                    for row in &mut rows {
                        row.resize(CATALOG_ROW_WIDTH, Value::Null);
                    }
                    let rows = execution.materialize(rows)?;
                    execution
                        .providers
                        .borrow_mut()
                        .insert(relation.name.clone(), rows);
                }
                providers.push(execution.providers.borrow()[&relation.name].clone());
            }
        }
        let mut rows = if let Some(function) = &self.select.from.function {
            let mut scope = self.clone();
            scope.select.joins.clear();
            scope.select.from.function = None;
            self.series_rows(&scope, &function.expr, &[], execution)?
        } else {
            providers[0].as_ref().clone()
        };
        if matches!(
            self.select.from.name.as_str(),
            "pg_database" | "pg_namespace" | "pg_class" | "pg_type" | "pg_proc"
        ) && self.select.from.cte_id.is_none()
            && !self.select.joins.is_empty()
        {
            if let Some(filter) = self
                .select
                .filter
                .as_ref()
                .and_then(|e| self.base_identity_filter(e))
            {
                let mut selected = Vec::new();
                for row in rows {
                    check_catalog_cancel(execution.cancel)?;
                    if matches!(self.evaluate(filter, &row, execution)?, Value::Text(s) if s == "true")
                    {
                        selected.push(row);
                    }
                }
                rows = selected;
            }
        }
        for (index, join) in self.select.joins.iter().enumerate() {
            let mut scope = self.clone();
            scope.select.joins.truncate(index + 1);
            let right = providers[index + 1].as_ref();
            let mut joined = Vec::new();
            for (left_index, left) in rows.into_iter().enumerate() {
                #[cfg(test)]
                maybe_pause_catalog_traversal_barrier(
                    &execution.database,
                    CatalogTraversalBarrierStage::JoinTraversal,
                    &join.relation.name,
                    left_index,
                    execution.cancel,
                );
                check_catalog_cancel(execution.cancel)?;
                let mut matched = false;
                let lateral;
                let right = if let Some(function) = &join.relation.function
                    && join.relation.name != "generate_series"
                {
                    let mut input_scope = self.clone();
                    input_scope.select.joins.truncate(index);
                    let values = match &function.expr {
                        Expr::Call(path, args) if path.last().is_some_and(|n| n == "unnest") => {
                            numeric_array_values(
                                &input_scope.evaluate(&args[0], &left, execution)?,
                            )?
                        }
                        expr => vec![input_scope.evaluate(expr, &left, execution)?],
                    };
                    let mut generated = Vec::new();
                    for (position, value) in values.into_iter().enumerate() {
                        execution.comparison()?;
                        let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                        row[0] = value;
                        if function.ordinality {
                            row[1] = Value::Signed((position + 1) as i64);
                        }
                        generated.push(row);
                    }
                    lateral = execution.materialize(generated)?;
                    lateral.as_ref()
                } else {
                    right
                };
                for right in right {
                    execution.comparison()?;
                    let mut candidate = left.clone();
                    candidate.extend_from_slice(right);
                    if matches!(scope.evaluate(&join.on, &candidate, execution)?, Value::Text(s) if s == "true")
                    {
                        matched = true;
                        joined.push(candidate);
                        if joined.len() > MAX_CATALOG_ROWS {
                            return Err(catalog_row_limit());
                        }
                    }
                }
                if join.left && !matched {
                    let mut candidate = left;
                    candidate.extend(vec![Value::Null; CATALOG_ROW_WIDTH]);
                    joined.push(candidate);
                    if joined.len() > MAX_CATALOG_ROWS {
                        return Err(catalog_row_limit());
                    }
                }
            }
            rows = joined;
        }
        self.project(rows, execution, display)
    }
    fn provider_rows(
        &self,
        name: &str,
        context: &dyn TiDBContext,
        snapshot: Option<&astersql_infoschema::SchemaRef>,
        database: &str,
        cancel: &CancellationToken,
        execution: &Execution<'_>,
    ) -> ConnResult<Vec<Vec<Value>>> {
        #[cfg(test)]
        crate::pg_catalog_test::pause_before_snapshot_provider(database, name, snapshot);
        if name != "pg_authid"
            && crate::pg_oid::SYSTEM_RELATIONS
                .iter()
                .any(|(relation, _)| *relation == name)
            && !context.pg_role_administrator()?
        {
            let namespaces = execution.type_namespaces()?;
            if namespaces.iter().any(|fact| fact.standard.is_some()) {
                let identity = execution.session_identity()?;
                let allowed = astersql_session::runtime::pg_system_catalog_select(
                    name,
                    &namespaces,
                    &execution.role_facts()?,
                    &identity.1,
                )
                .map_err(crate::runtime::session_protocol_error)?;
                if !allowed {
                    return Err(ConnError::PgFunction(
                        astersql_session::runtime::PgFunctionError {
                            state: "42501",
                            message: format!("permission denied for table {name}"),
                            detail: None,
                            hint: None,
                            position: None,
                        },
                    ));
                }
            } else if matches!(
                name,
                "pg_tablespace"
                    | "pg_foreign_data_wrapper"
                    | "pg_foreign_server"
                    | "pg_foreign_table"
                    | "pg_policy"
            ) {
                return Err(database_identity_unavailable(
                    "standard catalog identity is unavailable",
                ));
            }
        }
        let mut rows = match name {
            "__pg_scalar" => vec![vec![Value::Null; CATALOG_ROW_WIDTH]],
            "information_schema.table_constraints"
            | "information_schema.key_column_usage"
            | "information_schema.referential_constraints"
            | "information_schema.constraint_column_usage" => {
                let column_usage = name == "information_schema.constraint_column_usage";
                let key_usage = name == "information_schema.key_column_usage";
                let referential = name == "information_schema.referential_constraints";
                let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                let facts = context
                    .pg_namespace_facts()
                    .transpose()?
                    .ok_or(ConnError::UnsupportedCommand(0))?;
                let local = context.pg_local_temporary_models()?;
                let mut tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ConnError::Session(e.to_string()))?;
                tables.extend(
                    local
                        .iter()
                        .cloned()
                        .map(|m| astersql_infoschema::Table::from_model(m).0),
                );
                let constraints = index_constraint_rows_with_local(
                    "pg_constraint",
                    snapshot.as_ref(),
                    database,
                    cancel,
                    &facts,
                    local,
                )?;
                let mut rows = Vec::new();
                let mut indexes = None;
                for con in &constraints {
                    if referential && con[2] != Value::Text("f".into()) {
                        continue;
                    }
                    let Some(kind) = (match &con[2] {
                        Value::Text(k) => match k.as_str() {
                            "p" => Some("PRIMARY KEY"),
                            "u" => Some("UNIQUE"),
                            "f" => Some("FOREIGN KEY"),
                            "c" | "n" => Some("CHECK"),
                            _ => None,
                        },
                        _ => None,
                    }) else {
                        continue;
                    };
                    let model = tables
                        .iter()
                        .filter_map(|t| t.model_meta.as_ref())
                        .find(|m| {
                            crate::pg_oid::table_oid(m.ID)
                                .ok()
                                .map(|id| Value::Signed(id as i64))
                                == Some(con[3].clone())
                        })
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    if !key_usage
                        && !column_usage
                        && !context
                            .pg_standard_constraint_visible(database.into(), model.clone())?
                    {
                        continue;
                    }
                    if model.Partition.is_some() {
                        return Err(ConnError::UnsupportedCommand(0));
                    }
                    let (schema, name) = match &model.PostgreSQLNamespace {
                        Some((id, name)) => (
                            facts
                                .iter()
                                .find(|f| f.id == *id)
                                .ok_or(ConnError::UnsupportedCommand(0))?
                                .name
                                .as_str(),
                            name.as_str(),
                        ),
                        None => ("public", model.Name.O.as_str()),
                    };
                    if column_usage {
                        // FK dependencies belong to the referenced table; CHECK conkey
                        // was rendered from bound column IDs, including constant zero keys.
                        let target = if kind == "FOREIGN KEY" {
                            tables
                                .iter()
                                .filter_map(|t| t.model_meta.as_ref())
                                .find(|m| {
                                    crate::pg_oid::table_oid(m.ID)
                                        .ok()
                                        .map(|id| Value::Signed(id as i64))
                                        == Some(con[7].clone())
                                })
                                .ok_or(ConnError::UnsupportedCommand(0))?
                        } else {
                            model
                        };
                        if !context.pg_standard_view_owner(target.clone())? {
                            continue;
                        }
                        let target_schema = match &target.PostgreSQLNamespace {
                            Some((id, _)) => facts
                                .iter()
                                .find(|f| f.id == *id)
                                .ok_or(ConnError::UnsupportedCommand(0))?
                                .name
                                .as_str(),
                            None => "public",
                        };
                        let target_name = target
                            .PostgreSQLNamespace
                            .as_ref()
                            .map_or(target.Name.O.as_str(), |(_, n)| n.as_str());
                        let keys = if kind == "FOREIGN KEY" {
                            &con[8]
                        } else {
                            &con[5]
                        };
                        let keys = match keys {
                            Value::Null if con[2] == Value::Text("c".into()) => "",
                            Value::Text(v) => v
                                .strip_prefix('{')
                                .and_then(|v| v.strip_suffix('}'))
                                .ok_or(ConnError::UnsupportedCommand(0))?,
                            _ => return Err(ConnError::UnsupportedCommand(0)),
                        };
                        let slots = target
                            .postgresql_attribute_slots()
                            .map_err(|_| ConnError::UnsupportedCommand(0))?;
                        let mut seen = std::collections::BTreeSet::new();
                        for key in keys.split(',').filter(|k| !k.is_empty()) {
                            check_catalog_cancel(cancel)?;
                            let attnum = key
                                .parse::<usize>()
                                .ok()
                                .filter(|n| *n > 0)
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if !seen.insert(attnum) {
                                continue;
                            }
                            let (id, dropped) = slots
                                .get(attnum - 1)
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if *dropped {
                                continue;
                            }
                            let column = target
                                .Columns
                                .iter()
                                .find(|c| {
                                    c.ID == *id
                                        && c.State == astersql_meta_model::StatePublic
                                        && !c.Hidden
                                })
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            rows.push(vec![
                                Value::Text(database.into()),
                                Value::Text(target_schema.into()),
                                Value::Text(target_name.into()),
                                Value::Text(column.Name.O.clone()),
                                Value::Text(database.into()),
                                Value::Text(schema.into()),
                                con[1].clone(),
                            ]);
                            if rows.len() > MAX_CATALOG_ROWS {
                                return Err(catalog_row_limit());
                            }
                        }
                        continue;
                    }
                    if referential {
                        // Follow the FK's real supporting index and referenced relation.
                        // An independent unique index has no parent p/u constraint.
                        let parent = constraints.iter().find(|p| {
                            matches!(&p[2], Value::Text(k) if k == "p" || k == "u")
                                && p[6] == con[6]
                                && p[3] == con[7]
                        });
                        let parent_schema = if let Some(parent) = parent {
                            let parent_model = tables
                                .iter()
                                .filter_map(|t| t.model_meta.as_ref())
                                .find(|m| {
                                    crate::pg_oid::table_oid(m.ID)
                                        .ok()
                                        .map(|id| Value::Signed(id as i64))
                                        == Some(parent[3].clone())
                                })
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            Some(match &parent_model.PostgreSQLNamespace {
                                Some((id, _)) => facts
                                    .iter()
                                    .find(|f| f.id == *id)
                                    .ok_or(ConnError::UnsupportedCommand(0))?
                                    .name
                                    .clone(),
                                None => "public".into(),
                            })
                        } else {
                            None
                        };
                        let mapped = |v: &Value, mapping: &[(&str, &str)]| -> ConnResult<Value> {
                            mapping
                                .iter()
                                .find(|(code, _)| *v == Value::Text((*code).into()))
                                .map(|(_, text)| Value::Text((*text).into()))
                                .ok_or(ConnError::UnsupportedCommand(0))
                        };
                        let actions = &[
                            ("a", "NO ACTION"),
                            ("r", "RESTRICT"),
                            ("c", "CASCADE"),
                            ("n", "SET NULL"),
                            ("d", "SET DEFAULT"),
                        ];
                        rows.push(vec![
                            Value::Text(database.into()),
                            Value::Text(schema.into()),
                            con[1].clone(),
                            parent.map_or(Value::Null, |_| Value::Text(database.into())),
                            parent_schema.map_or(Value::Null, Value::Text),
                            parent.map_or(Value::Null, |p| p[1].clone()),
                            mapped(&con[22], &[("s", "NONE"), ("f", "FULL"), ("p", "PARTIAL")])?,
                            mapped(&con[9], actions)?,
                            mapped(&con[10], actions)?,
                        ]);
                        if rows.len() > MAX_CATALOG_ROWS {
                            return Err(catalog_row_limit());
                        }
                        continue;
                    }
                    if key_usage {
                        if !matches!(kind, "PRIMARY KEY" | "UNIQUE" | "FOREIGN KEY") {
                            continue;
                        }
                        let parse_keys = |v: &Value, vector: bool| -> ConnResult<Vec<i16>> {
                            let Value::Text(v) = v else {
                                return Err(ConnError::UnsupportedCommand(0));
                            };
                            let text = if vector {
                                v.as_str()
                            } else {
                                v.strip_prefix('{')
                                    .and_then(|v| v.strip_suffix('}'))
                                    .ok_or(ConnError::UnsupportedCommand(0))?
                            };
                            if text.is_empty() {
                                return Err(ConnError::UnsupportedCommand(0));
                            }
                            text.split(if vector { ' ' } else { ',' })
                                .map(|v| {
                                    v.parse::<i16>()
                                        .ok()
                                        .filter(|n| *n > 0)
                                        .ok_or(ConnError::UnsupportedCommand(0))
                                })
                                .collect()
                        };
                        // conkey carries persistent attribute numbers in constraint order.
                        // Filtering permissions must retain that original ordinality.
                        let keys = parse_keys(&con[5], false)?;
                        let parent = if kind == "FOREIGN KEY" {
                            if indexes.is_none() {
                                indexes = Some(index_constraint_rows_with_local(
                                    "pg_index",
                                    snapshot.as_ref(),
                                    database,
                                    cancel,
                                    &facts,
                                    context.pg_local_temporary_models()?,
                                )?);
                            }
                            let index = indexes
                                .as_ref()
                                .unwrap()
                                .iter()
                                .find(|i| i[0] == con[6] && i[1] == con[7])
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            // The FK may reference a permutation of the parent unique
                            // index: invert confkey against that actual index's indkey.
                            let index_keys = parse_keys(&index[7], true)?;
                            let referenced = parse_keys(&con[8], false)?;
                            if referenced.len() != keys.len() {
                                return Err(ConnError::UnsupportedCommand(0));
                            }
                            Some((referenced, index_keys))
                        } else {
                            None
                        };
                        let slots = model
                            .postgresql_attribute_slots()
                            .map_err(|_| ConnError::UnsupportedCommand(0))?;
                        for (ordinal, attnum) in keys.iter().enumerate() {
                            check_catalog_cancel(cancel)?;
                            let (id, dropped) = slots
                                .get((*attnum as usize) - 1)
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if *dropped {
                                continue;
                            }
                            let column = model
                                .Columns
                                .iter()
                                .find(|c| {
                                    c.ID == *id
                                        && c.State == astersql_meta_model::StatePublic
                                        && !c.Hidden
                                })
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if !context.pg_standard_column_visible(
                                database.into(),
                                model.clone(),
                                column.Name.O.clone(),
                            )? {
                                continue;
                            }
                            let position = if let Some((referenced, index_keys)) = &parent {
                                let matches: Vec<_> = index_keys
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, v)| **v == referenced[ordinal])
                                    .collect();
                                if matches.len() != 1 {
                                    return Err(ConnError::UnsupportedCommand(0));
                                }
                                Value::Signed((matches[0].0 + 1) as i64)
                            } else {
                                Value::Null
                            };
                            rows.push(vec![
                                Value::Text(database.into()),
                                Value::Text(schema.into()),
                                con[1].clone(),
                                Value::Text(database.into()),
                                Value::Text(schema.into()),
                                Value::Text(name.into()),
                                Value::Text(column.Name.O.clone()),
                                Value::Signed((ordinal + 1) as i64),
                                position,
                            ]);
                            if rows.len() > MAX_CATALOG_ROWS {
                                return Err(catalog_row_limit());
                            }
                        }
                        continue;
                    }
                    let yes_no = |v: &Value| match v {
                        Value::Text(v) if v == "true" => Value::Text("YES".into()),
                        Value::Text(v) if v == "false" => Value::Text("NO".into()),
                        _ => Value::Null,
                    };
                    let nulls = if kind == "UNIQUE" {
                        // The existing index provider records the supported NULL-distinct
                        // key semantics. Missing/unsupported metadata remains unavailable.
                        if indexes.is_none() {
                            indexes = Some(index_constraint_rows_with_local(
                                "pg_index",
                                snapshot.as_ref(),
                                database,
                                cancel,
                                &facts,
                                context.pg_local_temporary_models()?,
                            )?);
                        }
                        let indexes = indexes.as_ref().unwrap();
                        indexes
                            .iter()
                            .find(|i| i[0] == con[6])
                            .map_or(Value::Null, |i| match &i[6] {
                                Value::Text(v) if v == "false" => Value::Text("YES".into()),
                                Value::Text(v) if v == "true" => Value::Text("NO".into()),
                                _ => Value::Null,
                            })
                    } else {
                        Value::Null
                    };
                    rows.push(vec![
                        Value::Text(database.into()),
                        Value::Text(schema.into()),
                        con[1].clone(),
                        Value::Text(database.into()),
                        Value::Text(schema.into()),
                        Value::Text(name.into()),
                        Value::Text(kind.into()),
                        yes_no(&con[11]),
                        yes_no(&con[12]),
                        yes_no(&con[24]),
                        nulls,
                    ]);
                }
                rows
            }
            "information_schema.columns" => {
                let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                let facts = context
                    .pg_namespace_facts()
                    .transpose()?
                    .ok_or(ConnError::UnsupportedCommand(0))?;
                let mut tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ConnError::Session(e.to_string()))?;
                tables.extend(
                    context
                        .pg_local_temporary_models()?
                        .into_iter()
                        .map(|m| astersql_infoschema::Table::from_model(m).0),
                );
                let mut rows = Vec::new();
                for table in tables {
                    check_catalog_cancel(cancel)?;
                    let model = table
                        .model_meta
                        .as_ref()
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    if model.State != astersql_meta_model::StatePublic || model.Sequence.is_some() {
                        continue;
                    }
                    if model.GetPartitionInfo().is_some()
                        || model.TempTableType == astersql_meta_model::TempTableGlobal
                    {
                        return Err(ConnError::UnsupportedCommand(0));
                    }
                    let schema = if let Some((id, _)) = &model.PostgreSQLNamespace {
                        facts
                            .iter()
                            .find(|f| f.id == *id)
                            .ok_or(ConnError::UnsupportedCommand(0))?
                            .name
                            .as_str()
                    } else {
                        "public"
                    };
                    let name = model
                        .PostgreSQLNamespace
                        .as_ref()
                        .map_or(model.Name.O.as_str(), |(_, n)| n.as_str());
                    let slots = model
                        .postgresql_attribute_slots()
                        .map_err(|_| ConnError::UnsupportedCommand(0))?;
                    for (slot, (id, dropped)) in slots.iter().enumerate() {
                        if *dropped {
                            continue;
                        }
                        let column = model
                            .Columns
                            .iter()
                            .find(|c| c.ID == *id)
                            .ok_or(ConnError::UnsupportedCommand(0))?;
                        if column.Hidden
                            || column.State != astersql_meta_model::StatePublic
                            || !context.pg_standard_column_visible(
                                database.into(),
                                model.clone(),
                                column.Name.O.clone(),
                            )?
                        {
                            continue;
                        }
                        let (oid, modifier) = native_column_type(column)?;
                        let tp = COLUMN_TYPES
                            .iter()
                            .find(|t| t.oid == oid)
                            .ok_or(ConnError::UnsupportedCommand(0))?;
                        let standard_name = if tp.element != 0 {
                            "ARRAY"
                        } else {
                            match oid {
                                16 => "boolean",
                                17 => "bytea",
                                18 => r#""char""#,
                                19 => "name",
                                20 => "bigint",
                                21 => "smallint",
                                23 => "integer",
                                25 => "text",
                                26 => "oid",
                                700 => "real",
                                701 => "double precision",
                                1042 => "character",
                                1043 => "character varying",
                                1082 => "date",
                                1083 => "time without time zone",
                                1114 => "timestamp without time zone",
                                1184 => "timestamp with time zone",
                                1186 => "interval",
                                1700 => "numeric",
                                114 => "json",
                                3802 => "jsonb",
                                2950 => "uuid",
                                1560 => "bit",
                                1562 => "bit varying",
                                _ => "USER-DEFINED",
                            }
                        };
                        let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                        for (i, v) in [
                            (0, database),
                            (1, schema),
                            (2, name),
                            (3, column.Name.O.as_str()),
                            (
                                6,
                                if astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag()) {
                                    "NO"
                                } else {
                                    "YES"
                                },
                            ),
                            (7, standard_name),
                            (25, database),
                            (26, "pg_catalog"),
                            (27, tp.name),
                        ] {
                            row[i] = Value::Text(v.into());
                        }
                        row[4] = Value::Signed((slot + 1) as i64);
                        row[32] = Value::Text((slot + 1).to_string());
                        standard_column_size(&mut row, oid, modifier)?;
                        row[33] = Value::Text("NO".into());
                        // Private lookup keys; metadata is resolved only if requested,
                        // against this Execute's snapshot, after row filtering.
                        row[STANDARD_COLUMN_MODEL_SLOT] = Value::Signed(model.ID);
                        row[STANDARD_COLUMN_ID_SLOT] = Value::Signed(column.ID);
                        rows.push(row);
                        if rows.len() > MAX_CATALOG_ROWS {
                            return Err(catalog_row_limit());
                        }
                    }
                }
                rows
            }
            "information_schema.views" => {
                let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                let facts = context
                    .pg_namespace_facts()
                    .transpose()?
                    .ok_or(ConnError::UnsupportedCommand(0))?;
                let tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ConnError::Session(e.to_string()))?;
                let mut rows = Vec::new();
                // These immutable registered providers are real pg_class views
                // with public SELECT, but have no writable projection or triggers.
                let standard = facts
                    .iter()
                    .find_map(|f| f.standard.as_ref())
                    .ok_or(ConnError::UnsupportedCommand(0))?;
                for (id, name) in [
                    (standard.schemata, "schemata"),
                    (standard.tables, "tables"),
                    (standard.views, "views"),
                    (standard.columns, "columns"),
                    (standard.table_constraints, "table_constraints"),
                    (standard.key_column_usage, "key_column_usage"),
                    (standard.referential_constraints, "referential_constraints"),
                    (standard.constraint_column_usage, "constraint_column_usage"),
                ] {
                    let mut row = vec![
                        Value::Text(database.into()),
                        Value::Text("information_schema".into()),
                        Value::Text(name.into()),
                        Value::Null,
                        Value::Text("NONE".into()),
                    ];
                    row.extend((0..5).map(|_| Value::Text("NO".into())));
                    row.resize(CATALOG_ROW_WIDTH, Value::Null);
                    row[10] = Value::Signed(id);
                    rows.push(row);
                }

                for table in &tables {
                    check_catalog_cancel(cancel)?;
                    let model = table
                        .model_meta
                        .as_ref()
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    if model.State != astersql_meta_model::StatePublic
                        || model.View.is_none()
                        || !context.pg_standard_table_visible(database.into(), model.clone())?
                    {
                        continue;
                    }
                    let schema = match &model.PostgreSQLNamespace {
                        Some((id, _)) => facts
                            .iter()
                            .find(|f| f.id == *id)
                            .ok_or(ConnError::UnsupportedCommand(0))?
                            .name
                            .as_str(),
                        None => "public",
                    };
                    let name = model
                        .PostgreSQLNamespace
                        .as_ref()
                        .map_or(model.Name.O.as_str(), |(_, name)| name.as_str());
                    // Defer owner/definition checks until the requested row's
                    // projection, so unrelated names remain usable.
                    let flag = standard_table_insertable(
                        snapshot.as_ref(),
                        database,
                        model,
                        &mut Default::default(),
                    )
                    .map(|v| Value::Text(if v { "YES" } else { "NO" }.into()))
                    .unwrap_or(Value::Null);
                    let bound = model.PostgreSQLView.as_ref();
                    let check = bound
                        .filter(|b| {
                            model.View.as_ref().is_some_and(|v| {
                                v.SelectStmt == b.SourceSQL && v.CheckOption == b.CheckOption
                            })
                        })
                        .and_then(|b| match (b.CheckOptionSpecified, b.CheckOption) {
                            (Some(false), _) => Some("NONE"),
                            (Some(true), astersql_meta_model::ast::model::CheckOptionLocal) => {
                                Some("LOCAL")
                            }
                            (Some(true), astersql_meta_model::ast::model::CheckOptionCascaded) => {
                                Some("CASCADED")
                            }
                            _ => None,
                        })
                        .map_or(Value::Null, |s| Value::Text(s.into()));
                    let trigger = bound
                        .and_then(|b| b.NoInsteadOfTriggers)
                        .filter(|v| *v)
                        .map_or(Value::Null, |_| Value::Text("NO".into()));
                    let mut row = vec![
                        Value::Text(database.into()),
                        Value::Text(schema.into()),
                        Value::Text(name.into()),
                        Value::Null,
                        check,
                        flag.clone(),
                        flag,
                        trigger.clone(),
                        trigger.clone(),
                        trigger,
                    ];
                    row.resize(CATALOG_ROW_WIDTH, Value::Null);
                    row[10] = Value::Signed(model.ID);
                    rows.push(row);
                }
                rows
            }
            "information_schema.tables" => {
                let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                let facts = context
                    .pg_namespace_facts()
                    .transpose()?
                    .ok_or(ConnError::UnsupportedCommand(0))?;
                // Catalog relations have public SELECT and the same registered
                // identities as pg_class; standard views carry no writable columns.
                let administrator = context.user_identity()?.split('@').next() == Some("root");
                let mut rows: Vec<_> = crate::pg_oid::SYSTEM_RELATIONS
                    .iter()
                    .filter(|(name, _)| *name != "pg_authid" || administrator)
                    .map(|(name, _)| {
                        let is_view = *name == "pg_indexes";
                        vec![
                            Value::Text(database.into()),
                            Value::Text("pg_catalog".into()),
                            Value::Text((*name).into()),
                            Value::Text(if is_view { "VIEW" } else { "BASE TABLE" }.into()),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Text(if is_view { "NO" } else { "YES" }.into()),
                            Value::Text("NO".into()),
                            Value::Null,
                        ]
                    })
                    .collect();
                for name in [
                    "schemata",
                    "tables",
                    "views",
                    "columns",
                    "table_constraints",
                    "key_column_usage",
                    "referential_constraints",
                    "constraint_column_usage",
                ] {
                    rows.push(vec![
                        Value::Text(database.into()),
                        Value::Text("information_schema".into()),
                        Value::Text(name.into()),
                        Value::Text("VIEW".into()),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Text("NO".into()),
                        Value::Text("NO".into()),
                        Value::Null,
                    ]);
                }
                let mut tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ConnError::Session(e.to_string()))?;
                tables.extend(
                    context
                        .pg_local_temporary_models()?
                        .into_iter()
                        .map(|model| astersql_infoschema::Table::from_model(model).0),
                );
                for table in tables {
                    check_catalog_cancel(cancel)?;
                    let model = table
                        .model_meta
                        .as_ref()
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    if model.State != astersql_meta_model::StatePublic || model.Sequence.is_some() {
                        continue;
                    }
                    if !context.pg_standard_table_visible(database.into(), model.clone())? {
                        continue;
                    }
                    // Native partitioning/global temporary metadata does not
                    // establish a PG kind. Refuse that projection, preserving
                    // usable names and unrelated rows in the same snapshot.
                    let kind = if model.GetPartitionInfo().is_some()
                        || model.TempTableType == astersql_meta_model::TempTableGlobal
                    {
                        None
                    } else if model.TempTableType == astersql_meta_model::TempTableLocal {
                        Some("LOCAL TEMPORARY")
                    } else if model.View.is_some() {
                        Some("VIEW")
                    } else {
                        Some("BASE TABLE")
                    };
                    let schema = if let Some((id, _)) = &model.PostgreSQLNamespace {
                        facts
                            .iter()
                            .find(|f| f.id == *id)
                            .ok_or(ConnError::UnsupportedCommand(0))?
                            .name
                            .as_str()
                    } else {
                        "public"
                    };
                    let name = model
                        .PostgreSQLNamespace
                        .as_ref()
                        .map_or(model.Name.O.as_str(), |(_, name)| name.as_str());
                    let insertable = standard_table_insertable(
                        snapshot.as_ref(),
                        database,
                        model,
                        &mut std::collections::BTreeSet::new(),
                    )
                    .map(|v| if v { "YES" } else { "NO" });
                    rows.push(vec![
                        Value::Text(database.into()),
                        Value::Text(schema.into()),
                        Value::Text(name.into()),
                        kind.map_or(Value::Null, |kind| Value::Text(kind.into())),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        insertable.map_or(Value::Null, |s| Value::Text(s.into())),
                        Value::Text("NO".into()),
                        Value::Null,
                    ]);
                }
                rows
            }
            "information_schema.schemata" => {
                let facts = context.pg_namespace_facts().transpose()?.ok_or_else(|| {
                    database_identity_unavailable("namespace facts are unavailable")
                })?;
                execution.database_facts()?;
                let roles = execution.database_role_names.borrow();
                let mut rows = Vec::new();
                for fact in facts {
                    check_catalog_cancel(cancel)?;
                    let owner = fact.owner.and_then(|id| roles.get(&id)).ok_or_else(|| {
                        database_identity_unavailable("namespace owner identity is unavailable")
                    })?;
                    if !fact.acl_available {
                        return Err(database_identity_unavailable(
                            "namespace ACL source is unavailable",
                        ));
                    }
                    if fact.owner_usable || fact.can_create || fact.usage {
                        rows.push(vec![
                            Value::Text(database.into()),
                            Value::Text(fact.name),
                            Value::Text(owner.clone()),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                }
                rows
            }
            "pg_type" => {
                let mut rows = column_catalog_rows(
                    name,
                    snapshot
                        .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?
                        .as_ref(),
                    database,
                    cancel,
                )?;
                let namespaces = execution.type_namespaces()?;
                if let Some(standard) = namespaces.iter().find_map(|f| f.standard.as_ref()) {
                    for row in &mut rows {
                        if let Value::Signed(oid) = row[0] {
                            if let Some(owner) = standard.builtin_type_owners.get(&oid) {
                                row[11] = Value::Signed(*owner);
                            }
                        }
                    }
                    for (id, label, base) in standard_domain_types(&standard) {
                        let ty = COLUMN_TYPES
                            .iter()
                            .find(|ty| ty.oid == base)
                            .expect("standard domain base type");
                        let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                        row[0] = Value::Signed(namespace_oid(id)?);
                        row[1] = Value::Text(label.into());
                        row[2] = Value::Signed(namespace_oid(standard.namespace)?);
                        row[3] = Value::Text("d".into());
                        row[4] = Value::Text(if base == 23 { "N" } else { "S" }.into());
                        row[5] = Value::Signed(0);
                        row[6] = Value::Signed(base);
                        row[7] = Value::Signed(if id == standard.yes_or_no { 7 } else { -1 });
                        row[8] = Value::Signed(0);
                        row[10] = Value::Text("false".into());
                        if let Some(owner) = standard.type_owners.get(&id) {
                            row[11] = Value::Signed(*owner);
                        }
                        row[12] = Value::Signed(0);
                        row[13] = Value::Text("true".into());
                        row[16] = Value::Signed(0);
                        row[17] = Value::Text(",".into());
                        row[18] = Value::Signed(ty.length);
                        row[19] = Value::Text(ty.by_value.to_string());
                        row[22] = Value::Signed(DOMAIN_INPUT);
                        rows.push(row);
                    }
                }
                rows
            }
            "pg_authid" => {
                // This bounded provider exposes only registered PG identity facts,
                // never native account credentials. Keep the catalog administrator-only.
                if !context.pg_role_administrator()? {
                    return Err(ConnError::PgFunction(
                        astersql_session::runtime::PgFunctionError {
                            state: "42501",
                            message: "permission denied for table pg_authid".into(),
                            detail: None,
                            hint: None,
                            position: None,
                        },
                    ));
                }
                execution.database_facts()?;
                execution
                    .database_role_names
                    .borrow()
                    .iter()
                    .map(|(oid, name)| {
                        check_catalog_cancel(cancel)?;
                        Ok(vec![Value::Signed(*oid), Value::Text(name.clone())])
                    })
                    .collect::<ConnResult<Vec<_>>>()?
            }
            "pg_shadow" => {
                if context.pg_role_administrator()? {
                    return Err(database_identity_unavailable(
                        "raw authentication directory is not exposed",
                    ));
                }
                return Err(ConnError::PgFunction(
                    astersql_session::runtime::PgFunctionError {
                        state: "42501",
                        message: "permission denied for table pg_shadow".into(),
                        detail: None,
                        hint: None,
                        position: None,
                    },
                ));
            }
            "pg_auth_members" => {
                let facts = execution.role_facts()?;
                let mut rows = Vec::new();
                for edge in facts.iter().flat_map(|f| &f.memberships) {
                    check_catalog_cancel(cancel)?;
                    if edge.oid == 0 {
                        return Err(database_identity_unavailable(
                            "native membership options are unknown",
                        ));
                    }
                    rows.push(vec![
                        Value::Signed(edge.oid),
                        Value::Signed(edge.roleid),
                        Value::Signed(edge.member),
                        Value::Signed(edge.grantor),
                        Value::Text(if edge.admin_option { "t" } else { "f" }.into()),
                        Value::Text(if edge.inherit_option { "t" } else { "f" }.into()),
                        Value::Text(if edge.set_option { "t" } else { "f" }.into()),
                    ]);
                }
                rows
            }
            "pg_user" | "pg_roles" => {
                let facts = execution.role_facts()?;
                if name == "pg_user" && facts.iter().any(|f| f.can_login.is_none()) {
                    return Err(database_identity_unavailable(
                        "complete LOGIN membership requires explicit role declarations",
                    ));
                }
                facts
                    .into_iter()
                    .filter(|f| name == "pg_roles" || f.can_login == Some(true))
                    .map(|f| {
                        check_catalog_cancel(cancel)?;
                        // Slots 3..6 are explicit PG defaults only for PG declarations.
                        // The hidden availability flag makes unknown legacy projections refuse.
                        let known = Value::Text(f.attributes.is_some().to_string());
                        let attrs = f.attributes.unwrap_or_default();
                        Ok(vec![
                            Value::Signed(f.oid),
                            Value::Text(f.name),
                            f.can_login
                                .map_or(Value::Null, |v| Value::Text(v.to_string())),
                            Value::Text(attrs.superuser.to_string()),
                            Value::Text(attrs.create_db.to_string()),
                            Value::Text(attrs.replication.to_string()),
                            Value::Text(attrs.bypass_rls.to_string()),
                            Value::Text("********".into()),
                            Value::Null,
                            Value::Null,
                            known,
                            Value::Text(f.valid_until_known.to_string()),
                            attrs
                                .inherit
                                .map_or(Value::Null, |v| Value::Text(v.to_string())),
                            attrs
                                .create_role
                                .map_or(Value::Null, |v| Value::Text(v.to_string())),
                            attrs
                                .connection_limit
                                .map_or(Value::Null, |v| Value::Signed(v.into())),
                        ])
                    })
                    .collect::<ConnResult<Vec<_>>>()?
            }
            "pg_depend" => sequence_dependency_rows(
                snapshot
                    .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?
                    .as_ref(),
                database,
                cancel,
            )?,
            "pg_proc" => {
                let namespaces = execution.type_namespaces()?;
                let standard = namespaces.iter().find_map(|f| f.standard.as_ref());
                let owner = standard.map(|s| s.owner);
                let mut rows = function_rows();
                let template = rows[0].clone();
                let inputs = TYPE_INPUT_FUNCTIONS
                    .iter()
                    .map(|function| {
                        let mut row = template.clone();
                        row[0] = Value::Signed(function.oid);
                        row[1] = Value::Text(function.name.into());
                        row[5] = Value::Text(function.name.into());
                        row[8] = Value::Text(function.args.into());
                        row[12] = Value::Signed(function.result);
                        row[14] = Value::Text(function.volatility.into());
                        row[15] = Value::Text((function.oid != DOMAIN_INPUT).to_string());
                        row[19] = owner.map_or(Value::Null, Value::Signed);
                        row[22] = Value::Text("s".into());
                        row[25] = Value::Signed(if function.args == INPUT_STRING { 1 } else { 3 });
                        row
                    })
                    .collect::<Vec<_>>();
                rows.extend(inputs);
                for function in astersql_session::runtime::pg_extension_declarations(&namespaces) {
                    if rows.len() >= MAX_CATALOG_ROWS {
                        return Err(catalog_row_limit());
                    }
                    let mut row = template.clone();
                    row[0] = Value::Signed(function.oid);
                    row[1] = Value::Text(function.name.clone());
                    row[2] = Value::Signed(if function.namespace_name == "pg_catalog" {
                        11
                    } else {
                        i64::from(crate::pg_oid::namespace_oid(function.namespace)?)
                    });
                    row[5] = Value::Text(function.implementation);
                    row[6] = Value::Null;
                    row[8] = Value::Text(
                        function
                            .arguments
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                    row[12] = Value::Signed(function.result.into());
                    row[14] = Value::Text("v".into());
                    row[19] = Value::Signed(function.owner);
                    row[25] = Value::Signed(function.arguments.len() as i64);
                    rows.push(row);
                }
                if let Some(standard) = standard {
                    for row in &mut rows {
                        if let Value::Signed(oid) = row[0]
                            && let Some(owner) = standard.function_owners.get(&oid)
                        {
                            row[19] = Value::Signed(*owner);
                        }
                    }
                }
                let catalog_namespace = namespaces.iter().find(|n| n.name == "pg_catalog");
                for function in astersql_session::runtime::pg_sql_function_definitions(&namespaces)
                {
                    check_catalog_cancel(cancel)?;
                    if rows.len() >= MAX_CATALOG_ROWS {
                        return Err(catalog_row_limit());
                    }
                    let namespace = if catalog_namespace.is_some_and(|n| n.id == function.namespace)
                    {
                        11
                    } else {
                        namespace_oid(function.namespace)?
                    };
                    rows.push(sql_function_row(template.clone(), function, namespace)?);
                }
                rows
            }
            // Native physical partitions are not independent SQL relations in
            // this adapter. There are no PG inheritance edges to those objects.
            // PostgreSQL extension objects (foreign wrappers, custom operators,
            // policies, triggers and rewrite rules) have no native PG object
            // identity or definition. MySQL collations are not PG collations.
            "pg_inherits" | "pg_aggregate" => Vec::new(),
            // Neither the PG DDL adapter nor the shared model can create these
            // objects. Their relation definitions still supply typed empty results.
            "pg_statistic_ext"
            | "pg_publication"
            | "pg_publication_rel"
            | "pg_publication_namespace" => Vec::new(),
            "pg_settings" => vec![vec![
                Value::Text("max_index_keys".into()),
                Value::Text(astersql_parser_mysql::r#const::MaxKeyParts.to_string()),
            ]],
            "pg_am" => vec![
                // The logical access method identities follow PostgreSQL's pg_am.dat.
                vec![
                    Value::Signed(HEAP_ACCESS_METHOD),
                    Value::Text("heap".into()),
                    Value::Null,
                    Value::Text("t".into()),
                ],
                vec![
                    Value::Signed(BTREE_ACCESS_METHOD),
                    Value::Text("btree".into()),
                    Value::Null,
                    Value::Text("i".into()),
                ],
            ],
            "pg_amop" | "pg_amproc" => {
                // Internal integer index class IDs do not supply the required
                // family/operator/procedure/type membership facts. An empty
                // provider would hide missing builtins, even behind WHERE/LIMIT.
                return Err(database_identity_unavailable(
                    "PostgreSQL operator family member registration facts are unavailable",
                ));
            }
            "pg_opfamily" | "pg_opclass" => {
                let database_id = snapshot
                    .and_then(|snapshot| {
                        snapshot.SchemaByName(&astersql_infoschema::CiString::new(database))
                    })
                    .map(|schema| schema.id);
                // Only the verified C/UTF8 deployment has the complete bounded
                // registration. Unknown locales refuse before filters or LIMIT.
                if !execution.database_facts()?.iter().any(|fact| {
                    Some(fact.id) == database_id
                        && matches!(
                            fact.locale,
                            Some(astersql_session::runtime::PgDatabaseLocale::Utf8C)
                        )
                }) {
                    return Err(database_identity_unavailable(
                        "PostgreSQL btree comparison registration is unavailable",
                    ));
                }
                let owner = execution
                    .type_namespaces()?
                    .iter()
                    .find_map(|fact| {
                        fact.standard
                            .as_ref()
                            .and_then(|standard| standard.btree_registration_owner)
                    })
                    .ok_or_else(|| {
                        database_identity_unavailable(
                            "PostgreSQL btree registration owner is unavailable",
                        )
                    })?;
                if name == "pg_opclass" {
                    BTREE_OPCLASSES
                        .iter()
                        .map(|class| {
                            vec![
                                Value::Signed(class.oid),
                                Value::Signed(BTREE_ACCESS_METHOD),
                                Value::Null,
                                Value::Text(class.name.into()),
                                Value::Signed(class.input),
                                Value::Signed(0),
                                Value::Text("true".into()),
                                Value::Signed(class.family),
                                Value::Signed(owner),
                                Value::Signed(11),
                            ]
                        })
                        .collect()
                } else {
                    // The families are projected from the same class registry;
                    // integer widths intentionally share integer_ops.
                    let mut seen = std::collections::BTreeSet::new();
                    BTREE_OPCLASSES
                        .iter()
                        .filter(|class| seen.insert(class.family))
                        .map(|class| {
                            vec![
                                Value::Signed(class.family),
                                Value::Null,
                                Value::Text(class.family_name.into()),
                                Value::Signed(BTREE_ACCESS_METHOD),
                                Value::Signed(owner),
                                Value::Signed(11),
                            ]
                        })
                        .collect()
                }
            }
            "pg_collation" => {
                let id = snapshot
                    .and_then(|snapshot| {
                        snapshot.SchemaByName(&astersql_infoschema::CiString::new(database))
                    })
                    .map(|schema| schema.id);
                if !execution
                    .database_facts()?
                    .iter()
                    .any(|fact| Some(fact.id) == id && fact.locale.is_some())
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL collation provider, locale and comparison semantics are unavailable",
                    ));
                }
                let owner = execution
                    .type_namespaces()?
                    .iter()
                    .find(|ns| ns.name == "pg_catalog")
                    .and_then(|ns| ns.owner);
                [
                    (100, "default", "d", None),
                    (950, "C", "c", Some("C")),
                    (951, "POSIX", "c", Some("POSIX")),
                ]
                .into_iter()
                .map(|(oid, name, provider, locale)| {
                    let locale = locale.map_or(Value::Null, |s| Value::Text(s.into()));
                    vec![
                        Value::Signed(oid),
                        Value::Null,
                        Value::Text(name.into()),
                        locale.clone(),
                        locale,
                        owner.map_or(Value::Null, Value::Signed),
                        Value::Signed(11),
                        Value::Text(provider.into()),
                        Value::Text("true".into()),
                        Value::Signed(-1),
                        Value::Null,
                    ]
                })
                .collect()
            }
            "pg_rewrite" => {
                // A stored view definition does not provide a PG rule identity or
                // action tree. Materialize this gate before filters or LIMIT, so
                // a database with views cannot silently report missing rules.
                let snapshot = snapshot.ok_or_else(|| {
                    database_identity_unavailable("schema snapshot is unavailable")
                })?;
                let mut tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ConnError::Session(e.to_string()))?;
                tables.extend(
                    context
                        .pg_local_temporary_models()?
                        .into_iter()
                        .map(|m| astersql_infoschema::Table::from_model(m).0),
                );
                for table in tables {
                    check_catalog_cancel(cancel)?;
                    let model = table.model_meta.as_ref().ok_or_else(|| {
                        database_identity_unavailable("table metadata is unavailable")
                    })?;
                    if model.View.is_some() || model.MaterializedView.is_some() {
                        return Err(database_identity_unavailable(
                            "view rewrite rule identities and definitions are unavailable",
                        ));
                    }
                }
                Vec::new()
            }
            "pg_trigger" => {
                // Native FK enforcement is not represented by PG trigger/function
                // identities. A database containing an FK cannot truthfully expose
                // an empty trigger catalog, including on its referenced tables.
                // Providers materialize before filters: conservatively refuse the
                // whole read rather than infer absence from a WHERE or LIMIT.
                let snapshot = snapshot.ok_or_else(|| {
                    database_identity_unavailable("schema snapshot is unavailable")
                })?;
                let mut tables = snapshot
                    .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                    .map_err(|e| ConnError::Session(e.to_string()))?;
                tables.extend(
                    context
                        .pg_local_temporary_models()?
                        .into_iter()
                        .map(|m| astersql_infoschema::Table::from_model(m).0),
                );
                for table in tables {
                    check_catalog_cancel(cancel)?;
                    let model = table.model_meta.as_ref().ok_or_else(|| {
                        database_identity_unavailable("table metadata is unavailable")
                    })?;
                    if !model.ForeignKeys.is_empty() {
                        return Err(database_identity_unavailable(
                            "foreign key internal trigger identities and functions are unavailable",
                        ));
                    }
                }
                Vec::new()
            }
            "pg_operator" => [(94, 21), (96, 23), (410, 20)]
                .into_iter()
                .map(|(oid, input)| {
                    // The supported FK keys are signed integers. The shared runtime
                    // uses exact integer equality; these PG builtin identities describe
                    // that same comparison, without inventing an operator or function.
                    let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                    row[0] = Value::Signed(input);
                    row[1] = Value::Signed(input);
                    row[2] = Value::Signed(16);
                    row[3] = Value::Signed(11);
                    row[4] = Value::Signed(oid);
                    row[6] = Value::Text("=".into());
                    row[7] = Value::Text("b".into());
                    row
                })
                .collect(),
            "pg_language" => {
                let namespaces = execution.type_namespaces()?;
                let owner = namespaces
                    .iter()
                    .find_map(|f| f.standard.as_ref())
                    .and_then(|s| s.internal_language_owner);
                vec![
                    vec![
                        Value::Signed(INTERNAL_LANGUAGE_OID),
                        Value::Text("internal".into()),
                        owner.map_or(Value::Null, Value::Signed),
                        Value::Null,
                        Value::Signed(i64::from(owner.is_some())),
                    ],
                    // The SQL language is registered by the DDL adapter. This
                    // projection has no separate language owner or ACL fact.
                    vec![
                        Value::Signed(SQL_LANGUAGE_OID),
                        Value::Text("sql".into()),
                        Value::Null,
                        Value::Null,
                        Value::Signed(0),
                    ],
                ]
            }
            "pg_index" | "pg_indexes" | "pg_constraint" => index_constraint_rows(
                name,
                snapshot
                    .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?
                    .as_ref(),
                database,
                cancel,
                &context
                    .pg_namespace_facts()
                    .transpose()?
                    .unwrap_or_default(),
            )?,
            "pg_attribute" | "pg_attrdef" => column_catalog_rows(
                name,
                snapshot
                    .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?
                    .as_ref(),
                database,
                cancel,
            )?,
            "pg_class" | "pg_database" | "pg_namespace" => {
                let snapshot = snapshot.ok_or_else(|| {
                    if name == "pg_database" {
                        database_identity_unavailable("schema snapshot is unavailable")
                    } else {
                        ConnError::Session("schema snapshot is unavailable".into())
                    }
                })?;
                let schemas = snapshot.AllSchemas();
                if name == "pg_class" {
                    let mut rows = class_rows_with_cancel(snapshot.as_ref(), database, cancel)?;
                    for model in context.pg_local_temporary_models()? {
                        check_catalog_cancel(cancel)?;
                        let (namespace, label) = model
                            .PostgreSQLNamespace
                            .as_ref()
                            .ok_or(ConnError::UnsupportedCommand(0))?;
                        let mut row = class_row(
                            crate::pg_oid::table_oid(model.ID)?,
                            label,
                            namespace_oid(*namespace)? as u32,
                            "r",
                        );
                        row[11] = model.PostgreSQLOwner.map_or(Value::Null, Value::Signed);
                        rows.push(row);
                    }
                    rows
                } else if name == "pg_namespace" {
                    namespace_rows_for_context(context, snapshot.as_ref(), database, cancel)?
                } else {
                    let facts = execution
                        .database_facts()?
                        .into_iter()
                        .map(|f| (f.id, f))
                        .collect::<std::collections::BTreeMap<_, _>>();
                    // Enumerate every real database independently of CONNECT;
                    // shared descriptions are joined by the catalog evaluator.
                    schemas
                        .into_iter()
                        // Serving DDL reloads register native memory-only system
                        // schemas. They are not persistent PG database objects.
                        // Keep invalid ordinary IDs on the checked rejection path.
                        .filter(|schema| {
                            !(schema.id > 0
                                && astersql_infoschema::is_mem_schema_id(schema.id)
                                && matches!(
                                    schema.name.lower.as_str(),
                                    "information_schema" | "performance_schema" | "metrics_schema"
                                ))
                        })
                        .map(|schema| {
                            check_catalog_cancel(cancel)?;
                            // Both projections refer to the same native database object.
                            let oid = namespace_oid(schema.id).map_err(|_| {
                                database_identity_unavailable(
                                    "PostgreSQL database identity is unavailable",
                                )
                            })?;
                            let mut row = vec![
                                Value::Signed(oid),
                                Value::Text(schema.name.original.clone()),
                                Value::Null,
                                facts
                                    .get(&schema.id)
                                    .and_then(|f| f.is_template)
                                    .map_or(Value::Null, |v| Value::Text(v.to_string())),
                                facts
                                    .get(&schema.id)
                                    .and_then(|f| f.allow_connections)
                                    .map_or(Value::Null, |v| Value::Text(v.to_string())),
                                facts
                                    .get(&schema.id)
                                    .and_then(|f| f.owner.as_ref())
                                    .map_or(Value::Null, |(oid, _)| Value::Signed(*oid)),
                                Value::Null,
                                Value::Null,
                                // There is no PG XID source. Expose an explicitly
                                // nullable bigint state_number, never a native TSO.
                                Value::Null,
                                Value::Null,
                            ];
                            if matches!(
                                facts.get(&schema.id).and_then(|f| f.locale),
                                Some(astersql_session::runtime::PgDatabaseLocale::Utf8C)
                            ) {
                                row.extend([
                                    Value::Signed(6),
                                    Value::Text("c".into()),
                                    Value::Text("C".into()),
                                    Value::Text("C".into()),
                                    Value::Null,
                                    Value::Null,
                                ]);
                            }
                            Ok(row)
                        })
                        .collect::<ConnResult<Vec<_>>>()?
                }
            }
            // Shared database and local namespace comments retain their real
            // object classes; native relation comments remain in the local provider.
            "pg_shdescription" => catalog_object_comments(context, database, true)?,
            "pg_description" | "pg_sequence" => {
                let mut rows = native_metadata_rows(
                    name,
                    snapshot
                        .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?
                        .as_ref(),
                    database,
                    cancel,
                )?;
                if name == "pg_description" {
                    rows.extend(catalog_object_comments(context, database, false)?);
                }
                rows
            }
            // The shared model/native grammar has no RLS or policy objects;
            // SessionQuery rejects POLICY and every RLS state mutation before
            // publication. Thus this absence is an execution capability, not an
            // inference from zero policies (enabled RLS alone would deny rows).
            // These storage/foreign objects cannot be installed by the PG DDL
            // entry. Keep their typed catalogs empty, but still enforce the
            // current catalog SELECT ACL before returning even zero rows.
            "pg_tablespace"
            | "pg_foreign_data_wrapper"
            | "pg_foreign_server"
            | "pg_foreign_table"
            | "pg_policy" => Vec::new(),
            "pg_locks" => context
                .pg_active_xids()?
                .into_iter()
                .map(|xid| vec![Value::Signed(i64::from(xid))])
                .collect(),
            _ => unreachable!("validated catalog provider"),
        };
        if name == "pg_attribute" {
            for column in SYSTEM_CATALOG_ATTRIBUTES {
                check_catalog_cancel(cancel)?;
                let oid = crate::pg_oid::SYSTEM_RELATIONS
                    .iter()
                    .find(|(relation, _)| *relation == column.relation)
                    .expect("registered system catalog attribute")
                    .1;
                let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                row[0] = Value::Signed(i64::from(oid));
                row[1] = Value::Signed(i64::from(column.attribute));
                row[2] = Value::Text(column.name.into());
                row[3] = Value::Signed(i64::from(column.type_oid));
                row[4] = Value::Signed(-1);
                row[5] = Value::Signed(0);
                row[6] = Value::Text(
                    (!matches!(
                        (column.relation, column.slot),
                        ("pg_settings" | "pg_indexes", _)
                            | (
                                "pg_class",
                                CLASS_RELTUPLES | CLASS_RELPAGES | CLASS_RELOPTIONS
                            )
                    ))
                    .to_string(),
                );
                row[8] = Value::Text("true".into());
                let (collation, length) = match column.type_oid {
                    19 => (950, 64),        // name uses the C collation.
                    25 | 1009 => (100, -1), // text and text[] use the database default collation.
                    23 | 700 => (0, 4),
                    _ => unreachable!("registered system column type"),
                };
                row[15] = Value::Signed(collation);
                row[16] = Value::Signed(length);
                for slot in [7, 12] {
                    row[slot] = Value::Text("false".into());
                }
                for slot in [9, 10] {
                    row[slot] = Value::Text(String::new());
                }
                rows.push(row);
            }
        }
        if matches!(name, "pg_class" | "pg_attribute") {
            if let Some(fact) = context
                .pg_namespace_facts()
                .transpose()?
                .unwrap_or_default()
                .into_iter()
                .find(|f| f.standard.is_some())
            {
                let standard = fact.standard.unwrap();
                let domain_length = |domain| {
                    let (_, _, base) = standard_domain_types(&standard)
                        .into_iter()
                        .find(|(id, _, _)| *id == domain)
                        .expect("registered standard domain");
                    Value::Signed(
                        COLUMN_TYPES
                            .iter()
                            .find(|ty| ty.oid == base)
                            .expect("standard domain base type")
                            .length,
                    )
                };
                let relation = crate::pg_oid::table_oid(standard.columns)?;
                if name == "pg_class" {
                    let mut row = class_row(
                        relation,
                        "columns",
                        namespace_oid(standard.namespace)? as u32,
                        "v",
                    );
                    row[11] = Value::Signed(standard.owner);
                    rows.push(row);
                } else {
                    for (label, slot) in STANDARD_COLUMNS {
                        let domain = match slot {
                            4 | 8..=13 | 15 | 31 => standard.cardinal_number,
                            6 | 33 | 34 | 40 | 43 => standard.yes_or_no,
                            5 | 7 | 14 | 35..=39 | 41 | 42 => standard.character_data,
                            _ => standard.sql_identifier,
                        };
                        let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                        row[0] = Value::Signed(relation as i64);
                        row[1] = Value::Signed((slot + 1) as i64);
                        row[2] = Value::Text((*label).into());
                        row[3] = Value::Signed(namespace_oid(domain)?);
                        row[16] = domain_length(domain);
                        row[4] = Value::Signed(-1);
                        row[5] = Value::Signed(0);
                        for i in [6, 7, 12] {
                            row[i] = Value::Text("false".into());
                        }
                        row[8] = Value::Text("true".into());
                        row[9] = Value::Text(String::new());
                        row[10] = Value::Text(String::new());
                        rows.push(row);
                    }
                }
                for (view_id, label, labels) in [
                    (standard.schemata, "schemata", SCHEMATA_COLUMNS),
                    (standard.tables, "tables", TABLES_COLUMNS),
                    (standard.views, "views", VIEWS_COLUMNS),
                    (
                        standard.table_constraints,
                        "table_constraints",
                        TABLE_CONSTRAINTS_COLUMNS,
                    ),
                    (
                        standard.key_column_usage,
                        "key_column_usage",
                        KEY_COLUMN_USAGE_COLUMNS,
                    ),
                    (
                        standard.constraint_column_usage,
                        "constraint_column_usage",
                        CONSTRAINT_COLUMN_USAGE_COLUMNS,
                    ),
                    (
                        standard.referential_constraints,
                        "referential_constraints",
                        REFERENTIAL_CONSTRAINTS_COLUMNS,
                    ),
                ] {
                    let relation = crate::pg_oid::table_oid(view_id)?;
                    if name == "pg_class" {
                        let mut row = class_row(
                            relation,
                            label,
                            namespace_oid(standard.namespace)? as u32,
                            "v",
                        );
                        row[11] = Value::Signed(standard.owner);
                        rows.push(row);
                    } else {
                        for (slot, label) in labels.iter().enumerate() {
                            let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
                            row[0] = Value::Signed(relation as i64);
                            row[1] = Value::Signed((slot + 1) as i64);
                            row[2] = Value::Text((*label).into());
                            let domain = if view_id == standard.tables {
                                if tables_identifier(slot) {
                                    standard.sql_identifier
                                } else if matches!(slot, 9 | 10) {
                                    standard.yes_or_no
                                } else {
                                    standard.character_data
                                }
                            } else if view_id == standard.constraint_column_usage {
                                standard.sql_identifier
                            } else if view_id == standard.referential_constraints {
                                if slot < 6 {
                                    standard.sql_identifier
                                } else {
                                    standard.character_data
                                }
                            } else if view_id == standard.key_column_usage {
                                if slot < 7 {
                                    standard.sql_identifier
                                } else {
                                    standard.cardinal_number
                                }
                            } else if view_id == standard.table_constraints {
                                if slot < 6 {
                                    standard.sql_identifier
                                } else if slot == 6 {
                                    standard.character_data
                                } else {
                                    standard.yes_or_no
                                }
                            } else if view_id == standard.views {
                                if slot < 3 {
                                    standard.sql_identifier
                                } else if slot >= 5 {
                                    standard.yes_or_no
                                } else {
                                    standard.character_data
                                }
                            } else if slot == 6 {
                                standard.character_data
                            } else {
                                standard.sql_identifier
                            };
                            row[3] = Value::Signed(namespace_oid(domain)?);
                            row[16] = domain_length(domain);
                            row[4] = Value::Signed(-1);
                            row[5] = Value::Signed(0);
                            for index in [6, 7, 12] {
                                row[index] = Value::Text("false".into());
                            }
                            row[8] = Value::Text("true".into());
                            row[9] = Value::Text(String::new());
                            row[10] = Value::Text(String::new());
                            rows.push(row);
                        }
                    }
                }
            }
        }
        if name == "pg_attribute" {
            for row in &mut rows {
                let Value::Signed(oid) = row[3] else { continue };
                if let Some(ty) = COLUMN_TYPES.iter().find(|ty| ty.oid == oid) {
                    row.resize(row.len().max(17), Value::Null);
                    row[16] = Value::Signed(ty.length);
                }
            }
        }
        Ok(rows)
    }
    fn evaluate(&self, expr: &Expr, row: &[Value], execution: &Execution<'_>) -> ConnResult<Value> {
        let database = execution.database.as_str();
        let snapshot = execution.snapshot.as_deref();
        let evaluate = |expr: &Expr| self.evaluate(expr, row, execution);
        Ok(match expr {
            Expr::Column(path) => {
                let slot = self.column(path).expect("validated column").0;
                let local = slot % CATALOG_ROW_WIDTH;
                let base = slot - local;
                if row[base] != Value::Null
                    && row[slot] == Value::Null
                    && self
                        .relations()
                        .nth(slot / CATALOG_ROW_WIDTH)
                        .is_some_and(|r| {
                            matches!(
                                (r.name.as_str(), local),
                                ("pg_class", 4) | ("pg_attribute", 13) | ("pg_constraint", 16)
                            )
                        })
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL catalog row version is unavailable",
                    ));
                }
                if local == 15
                    && row[base] != Value::Null
                    && row[slot] == Value::Null
                    && self
                        .relations()
                        .nth(slot / CATALOG_ROW_WIDTH)
                        .is_some_and(|r| r.name == "pg_attribute")
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL column collation is unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_language")
                    && matches!(local, 2 | 3)
                    && row[base + 4] != Value::Signed(1)
                {
                    return Err(database_identity_unavailable(
                        "language ACL registration is unavailable",
                    ));
                }
                if let Some(relation) = self.relations().nth(slot / CATALOG_ROW_WIDTH) {
                    if matches!(relation.name.as_str(), "pg_user" | "pg_roles")
                        && row[base] != Value::Null
                        && ((matches!(local, 3..=6 | 9 | 12..=14)
                            && row[base + 10] != Value::Text("true".into()))
                            || (local == 8 && row[base + 11] != Value::Text("true".into()))
                            || (matches!(local, 12..=14) && row[slot] == Value::Null))
                    {
                        return Err(database_identity_unavailable(
                            "PostgreSQL role attribute requires explicit policy",
                        ));
                    }
                    if relation.name == "pg_roles"
                        && local == 2
                        && row[base] != Value::Null
                        && row[slot] == Value::Null
                    {
                        return Err(database_identity_unavailable(
                            "PostgreSQL LOGIN attribute requires explicit policy",
                        ));
                    }
                    if relation.name == "pg_authid" && local == 2 {
                        return Err(database_identity_unavailable(
                            "raw authentication attributes are not exposed",
                        ));
                    }
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "information_schema.columns")
                    && matches!(local, 5 | 34..=43)
                    && row[base] != Value::Null
                {
                    let (Value::Signed(table_id), Value::Signed(column_id)) = (
                        &row[base + STANDARD_COLUMN_MODEL_SLOT],
                        &row[base + STANDARD_COLUMN_ID_SLOT],
                    ) else {
                        return Err(ConnError::UnsupportedCommand(0));
                    };
                    let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                    let mut tables = snapshot
                        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                        .map_err(|e| ConnError::Session(e.to_string()))?;
                    tables.extend(
                        execution
                            .context
                            .pg_local_temporary_models()?
                            .into_iter()
                            .map(|m| astersql_infoschema::Table::from_model(m).0),
                    );
                    let model = tables
                        .iter()
                        .filter_map(|t| t.model_meta.as_ref())
                        .find(|m| m.ID == *table_id)
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    let column = model
                        .Columns
                        .iter()
                        .find(|c| c.ID == *column_id)
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    return standard_column_definition(snapshot, database, model, column, local);
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "information_schema.views")
                    && row[base] != Value::Null
                {
                    if local == 3 {
                        let Value::Signed(id) = row[base + 10] else {
                            return Err(ConnError::UnsupportedCommand(0));
                        };
                        let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                        let tables = snapshot
                            .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                            .map_err(|e| ConnError::Session(e.to_string()))?;
                        let model = if let Some(model) = tables
                            .iter()
                            .filter_map(|t| t.model_meta.as_ref())
                            .find(|m| m.ID == id)
                        {
                            model
                        } else {
                            let standard = execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default()
                                .into_iter()
                                .find_map(|f| f.standard)
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if ![
                                standard.schemata,
                                standard.tables,
                                standard.views,
                                standard.columns,
                                standard.table_constraints,
                                standard.key_column_usage,
                                standard.referential_constraints,
                                standard.constraint_column_usage,
                            ]
                            .contains(&id)
                            {
                                return Err(ConnError::UnsupportedCommand(0));
                            }
                            // Ownership comes from the same durable registry as
                            // pg_class. This is not a reconstructable SELECT.
                            let registered = std::sync::Arc::new(astersql_meta_model::TableInfo {
                                ID: id,
                                PostgreSQLOwner: Some(standard.owner),
                                ..Default::default()
                            });
                            if !execution.context.pg_standard_view_owner(registered)? {
                                return Ok(Value::Null);
                            }
                            return Err(database_identity_unavailable(
                                "registered standard view definition is unavailable",
                            ));
                        };
                        if !execution.context.pg_standard_view_owner(model.clone())? {
                            return Ok(Value::Null);
                        }
                        let oid = crate::pg_oid::table_oid(id)?;
                        return self.evaluate(
                            &Expr::Call(
                                vec!["pg_get_viewdef".into()],
                                vec![Expr::Integer(i64::from(oid))],
                            ),
                            row,
                            execution,
                        );
                    }
                    if local >= 4 && row[slot] == Value::Null {
                        return Err(database_identity_unavailable(
                            "PostgreSQL view analysis or trigger facts are unavailable",
                        ));
                    }
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "information_schema.tables")
                    && matches!(local, 3 | 9)
                    && row[base] != Value::Null
                    && row[slot] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL relation kind or view insertability facts are unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "information_schema.table_constraints")
                    && row[base] != Value::Null
                    && row[slot] == Value::Null
                    && (matches!(local, 7..=9)
                        || (local == 10 && row[base + 6] == Value::Text("UNIQUE".into())))
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL constraint execution state is unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_index")
                    && row[base] != Value::Null
                    && matches!(local, 9 | 10 | 13..=20)
                    && row[slot] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL index auxiliary identity or synchronous build evidence is unavailable",
                    ));
                }

                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_operator")
                    && row[base + 4] != Value::Null
                    && row[slot] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL operator auxiliary identity is unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_constraint")
                    && row[base] != Value::Null
                    && (matches!(local, 11..=13 | 23..=29)
                        || (matches!(local, 31..=33) && row[base + 2] == Value::Text("f".into())))
                    && row[slot] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL constraint validation, immediate execution or operator identity is unavailable",
                    ));
                }

                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_database")
                    && (10..=15).contains(&local)
                    && row[base] != Value::Null
                    && row[base + 10] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL database locale is unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_database")
                    && local == 6
                    && row[base] != Value::Null
                {
                    let facts = execution.database_facts()?;
                    let fact = facts
                        .iter()
                        .find(|f| {
                            namespace_oid(f.id).ok().map(Value::Signed).as_ref() == Some(&row[base])
                        })
                        .ok_or_else(|| {
                            database_identity_unavailable("database ACL is unavailable")
                        })?;
                    let text = fact.acl_text().map_err(|_| {
                        database_identity_unavailable("database ACL requires explicit migration")
                    })?;
                    return Ok(text.map_or(Value::Null, Value::Text));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_database")
                    && matches!(slot % CATALOG_ROW_WIDTH, 3..=5)
                    // NULL-extension of an unmatched outer join is a SQL NULL,
                    // not a legacy database with missing ownership metadata.
                    && row[slot - slot % CATALOG_ROW_WIDTH] != Value::Null
                    && row[slot] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL database owner or policy requires explicit administrator migration",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_proc")
                    && slot % CATALOG_ROW_WIDTH == 19
                    && row[slot - 19] != Value::Null
                {
                    match row[slot] {
                        Value::Signed(oid)
                            if execution.role_facts()?.iter().any(|role| role.oid == oid) => {}
                        _ => {
                            return Err(database_identity_unavailable(
                                "PostgreSQL function owner identity is unavailable",
                            ));
                        }
                    }
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_proc")
                    && local == 24
                    && row[base] != Value::Null
                {
                    // Only an actual proacl projection requires ACL provenance; identity lookups stay usable.
                    let types = execution.function_privileges()?;
                    let fact = &types
                        .iter()
                        .find(|(_, _, f)| row[base] == Value::Signed(f.id))
                        .ok_or_else(|| {
                            database_identity_unavailable(
                                "PostgreSQL function ACL source is unavailable",
                            )
                        })?
                        .2;
                    let text = astersql_session::runtime::pg_function_acl_text(fact)
                        .map_err(crate::runtime::session_protocol_error)?;
                    return Ok(text.map_or(Value::Null, Value::Text));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_type")
                    && local == 20
                    && row[base] != Value::Null
                {
                    // Only an actual typacl projection requires ACL provenance; identity lookups stay usable.
                    let roles = execution.role_facts()?;
                    let types = astersql_session::runtime::pg_type_facts(
                        &execution.type_namespaces()?,
                        &roles,
                    );
                    let fact = &types
                        .iter()
                        .find(|(_, _, f)| row[base] == Value::Signed(f.id))
                        .ok_or_else(|| {
                            database_identity_unavailable(
                                "PostgreSQL type ACL source is unavailable",
                            )
                        })?
                        .2;
                    let text = astersql_session::runtime::pg_type_acl_text(fact)
                        .map_err(crate::runtime::session_protocol_error)?;
                    return Ok(text.map_or(Value::Null, Value::Text));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_type")
                    && slot % CATALOG_ROW_WIDTH == 11
                    && row[slot - 11] != Value::Null
                {
                    match row[slot] {
                        Value::Signed(oid)
                            if execution.role_facts()?.iter().any(|f| f.oid == oid) => {}
                        _ => {
                            return Err(database_identity_unavailable(
                                "PostgreSQL type owner identity is unavailable",
                            ));
                        }
                    }
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_namespace")
                    && slot % CATALOG_ROW_WIDTH == 5
                    && row[slot - 5] != Value::Null
                    && row[slot] == Value::Null
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL namespace owner identity is unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_namespace")
                    && slot % CATALOG_ROW_WIDTH == 6
                    && row[slot - 6] != Value::Null
                    && row[slot + 1] != Value::Signed(1)
                {
                    return Err(database_identity_unavailable(
                        "PostgreSQL namespace ACL source is unavailable",
                    ));
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_attribute")
                    && slot % CATALOG_ROW_WIDTH == 14
                    && row[slot - 14] != Value::Null
                {
                    let facts = execution.table_privileges()?;
                    let model = facts
                        .models
                        .iter()
                        .find(|(_, _, m)| {
                            crate::pg_oid::table_oid(m.ID)
                                .is_ok_and(|oid| row[slot - 14] == Value::Signed(i64::from(oid)))
                        })
                        .ok_or_else(|| {
                            database_identity_unavailable("column ACL model unavailable")
                        })?;
                    let number = match row[slot - 13] {
                        Value::Signed(n) => n,
                        _ => {
                            return Err(database_identity_unavailable("column number unavailable"));
                        }
                    };
                    let slots = model.2.postgresql_attribute_slots().map_err(|_| {
                        database_identity_unavailable("column identity unavailable")
                    })?;
                    let Some((id, false)) =
                        usize::try_from(number - 1).ok().and_then(|n| slots.get(n))
                    else {
                        return Ok(Value::Null);
                    };
                    return astersql_session::runtime::pg_column_acl_text(
                        &model.2,
                        *id,
                        &execution.role_facts()?,
                    )
                    .map(|v| v.map_or(Value::Null, Value::Text))
                    .map_err(crate::runtime::session_protocol_error);
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_class")
                {
                    let local = slot % CATALOG_ROW_WIDTH;
                    if local == CLASS_RELOPTIONS
                        && row[base] != Value::Null
                        && row[base + CLASS_RELOPTIONS_KNOWN] != Value::Signed(1)
                    {
                        return Err(database_identity_unavailable(
                            "PostgreSQL relation storage options are unavailable",
                        ));
                    }
                    if local == CLASS_RELTUPLES {
                        let (Some(Value::Signed(table)), Some(Value::Signed(index))) = (
                            row.get(base + CLASS_INDEX_TABLE_ID),
                            row.get(base + CLASS_INDEX_ID),
                        ) else {
                            return Ok(Value::Null);
                        };
                        let mut counts = execution.index_entry_counts.borrow_mut();
                        let counts = counts.entry(*table).or_insert_with(|| {
                            execution.context.pg_analyzed_index_entry_counts(*table)
                        });
                        return Ok(counts
                            .get(index)
                            .map_or(Value::Null, |count| Value::Float(*count as f64)));
                    }
                    if local == 15 && row[slot - local] != Value::Null && row[slot] == Value::Null {
                        return Err(database_identity_unavailable(
                            "PostgreSQL access method is unavailable",
                        ));
                    }
                    if matches!(local, 7 | 8 | 16..=25)
                        && row[slot - local] != Value::Null
                        && (row[slot - local + 15] == Value::Null
                            || (local != 25 && row[slot] == Value::Null))
                    {
                        return Err(database_identity_unavailable(
                            "PostgreSQL relation detail is unavailable",
                        ));
                    }
                    if local == 3 && row[slot] == Value::Text("?".into()) {
                        return Err(database_identity_unavailable(
                            "native physical partition is not a PostgreSQL partitioned relation",
                        ));
                    }
                    if local == 13 && row[slot - local] != Value::Null {
                        let oid = &row[slot - local];
                        let facts = execution.table_privileges()?;
                        let model = facts
                            .models
                            .iter()
                            .find(|(_, _, m)| {
                                crate::pg_oid::table_oid(m.ID)
                                    .is_ok_and(|id| *oid == Value::Signed(i64::from(id)))
                            })
                            .ok_or_else(|| {
                                database_identity_unavailable("relation ACL source unavailable")
                            })?;
                        return astersql_session::runtime::pg_table_acl_text(
                            &model.2,
                            &execution.role_facts()?,
                        )
                        .map(|acl| acl.map_or(Value::Null, Value::Text))
                        .map_err(crate::runtime::session_protocol_error);
                    }
                    if local == 11 && row[slot - local] != Value::Null {
                        match row[slot] {
                            Value::Signed(oid)
                                if execution.database_role_name(oid)? != Value::Null => {}
                            _ => {
                                return Err(database_identity_unavailable(
                                    "PostgreSQL relation owner requires explicit administrator migration",
                                ));
                            }
                        }
                    }
                }
                if self
                    .relations()
                    .nth(slot / CATALOG_ROW_WIDTH)
                    .is_some_and(|r| r.name == "pg_constraint")
                    && slot % CATALOG_ROW_WIDTH == 14
                    && row[slot - 12] == Value::Text("c".into())
                {
                    return Err(ConnError::UnsupportedCommand(0));
                }
                row[slot].clone()
            }
            Expr::Null => Value::Null,
            Expr::TypedLiteral(inner, _, _) => evaluate(inner)?,
            Expr::Arithmetic(left, op, right) => match (evaluate(left)?, evaluate(right)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Text(a), Value::Text(b)) if *op == '|' => Value::Text(a + &b),
                (Value::Signed(a), Value::Signed(b)) if *op == '*' => {
                    let code = self.expr_type(expr).expect("validated multiplication").0;
                    let value = a.checked_mul(b).filter(|value| match code {
                        2 => i16::try_from(*value).is_ok(),
                        3 => i32::try_from(*value).is_ok(),
                        _ => true,
                    });
                    Value::Signed(value.ok_or_else(|| {
                        ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                            state: "22003",
                            message: "integer out of range".into(),
                            detail: None,
                            hint: None,
                            position: None,
                        })
                    })?)
                }
                (Value::Signed(a), Value::Signed(b)) => Value::Signed(
                    match op {
                        '-' => a.checked_sub(b),
                        '%' => a.checked_rem(b),
                        '&' => Some(a & b),
                        _ => None,
                    }
                    .ok_or_else(|| {
                        ConnError::Session("catalog arithmetic overflow or division by zero".into())
                    })?,
                ),
                _ => unreachable!("validated catalog arithmetic"),
            },
            Expr::RecordField(record, field) => match evaluate(record)? {
                Value::Null => Value::Null,
                Value::Text(record) => {
                    let (value, ordinal) = record[1..record.len() - 1]
                        .split_once(',')
                        .expect("validated key record");
                    let field = if field == "x" { value } else { ordinal };
                    if field.is_empty() {
                        Value::Null
                    } else {
                        Value::Signed(field.parse().expect("validated key record field"))
                    }
                }
                _ => unreachable!("validated catalog record"),
            },
            Expr::Subscript(input, index) => {
                let code = self.expr_type(input).expect("validated array").0;
                match (evaluate(input)?, evaluate(index)?) {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (Value::Text(text), Value::Signed(index))
                        if code == crate::pg_result::CatalogColumnType::NameArray as u8 =>
                    {
                        let items = crate::pg_result::catalog_array_items(&text)
                            .map_err(|error| ConnError::Session(error.to_string()))?;
                        index
                            .checked_sub(1)
                            .and_then(|i| usize::try_from(i).ok())
                            .and_then(|i| items.get(i).cloned().flatten())
                            .map_or(Value::Null, Value::Text)
                    }
                    (array, Value::Signed(index)) => {
                        let lower = if matches!(code, c if c==crate::pg_result::CatalogColumnType::Int2Vector as u8 || c==crate::pg_result::CatalogColumnType::OidVector as u8)
                        {
                            0
                        } else {
                            1
                        };
                        let values = numeric_array_values(&array)?;
                        index
                            .checked_sub(lower)
                            .and_then(|i| usize::try_from(i).ok())
                            .and_then(|i| values.get(i))
                            .cloned()
                            .unwrap_or(Value::Null)
                    }
                    _ => unreachable!("validated subscript"),
                }
            }
            Expr::ArrayAgg(_, _) | Expr::CountRows | Expr::RowNumber { .. } => {
                return Err(ConnError::UnsupportedCommand(0));
            }
            Expr::Any(value, input) => {
                let code = self.expr_type(input).expect("validated ANY array").0;
                let value = evaluate(value)?;
                let input = evaluate(input)?;
                if input == Value::Null {
                    return Ok(Value::Null);
                }
                use crate::pg_result::CatalogColumnType as Type;
                let values =
                    if code == Type::InternalCharArray as u8 || code == Type::NameArray as u8 {
                        let Value::Text(text) = input else {
                            unreachable!("validated char array")
                        };
                        crate::pg_result::catalog_array_items(&text)
                            .map_err(|error| ConnError::Session(error.to_string()))?
                            .into_iter()
                            .map(|item| item.map_or(Value::Null, Value::Text))
                            .collect()
                    } else {
                        numeric_array_values(&input)?
                    };
                let mut unknown = false;
                for element in values {
                    execution.comparison()?;
                    if value == Value::Null || element == Value::Null {
                        unknown = true;
                    } else if value == element {
                        return Ok(Value::Text("true".into()));
                    }
                }
                if unknown {
                    Value::Null
                } else {
                    Value::Text("false".into())
                }
            }
            Expr::ArrayUnnest { input, projection } => {
                let element_code = self.expr_type(input).expect("validated array").0;
                let input = evaluate(input)?;
                let element = numeric_array_element(element_code).unwrap();
                let mut values = Vec::new();
                for value in numeric_array_values(&input)? {
                    execution.comparison()?;
                    let literal =
                        Expr::TypedLiteral(Box::new(literal(&value, element)), element, 0);
                    let projection = unnest_projection(projection, &literal)
                        .map_err(|(_, message)| ConnError::Session(message))?;
                    values.push(evaluate(&projection)?);
                }
                Value::Text(array_text(values.into_iter()))
            }
            Expr::ArraySubquery(select) => {
                let query = self.correlated(select, Some((row, execution))).map_err(
                    |(state, message)| {
                        ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                            state,
                            message,
                            detail: None,
                            hint: None,
                            position: None,
                        })
                    },
                )?;
                let rows = query.execute_select(execution, false)?;
                Value::Text(array_text(rows.into_iter().map(|mut row| row.remove(0))))
            }
            Expr::ScalarSubquery(select) => {
                let query = self.correlated(select, Some((row, execution))).map_err(
                    |(state, message)| {
                        ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                            state,
                            message,
                            detail: None,
                            hint: None,
                            position: None,
                        })
                    },
                )?;
                let rows = query.execute_select(execution, false)?;
                if rows.len() > 1 {
                    return Err(ConnError::PgFunction(
                        astersql_session::runtime::PgFunctionError {
                            state: "21000",
                            message:
                                "more than one row returned by a subquery used as an expression"
                                    .into(),
                            detail: None,
                            hint: None,
                            position: None,
                        },
                    ));
                }
                rows.first()
                    .and_then(|row| row.first())
                    .cloned()
                    .unwrap_or(Value::Null)
            }
            Expr::Parameter(index) => evaluate(&self.parameter_values[*index])?,
            Expr::Integer(n) => Value::Signed(*n),
            Expr::Boolean(value) => Value::Text(value.to_string()),
            Expr::Text(s) => Value::Text(s.clone()),
            Expr::Cast(inner, target) => match (evaluate(inner)?, target) {
                (Value::Null, _) => Value::Null,
                (Value::Signed(n), CastType::Xid) => Value::Signed(n),
                (Value::Text(s), CastType::Xid) => {
                    let n = s.trim().parse::<i64>().map_err(|_| {
                        ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                            state: "22P02",
                            message: "invalid input syntax for type xid".into(),
                            detail: None,
                            hint: None,
                            position: None,
                        })
                    })?;
                    if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                        return Err(ConnError::PgFunction(
                            astersql_session::runtime::PgFunctionError {
                                state: "22003",
                                message: "value is out of range for type xid".into(),
                                detail: None,
                                hint: None,
                                position: None,
                            },
                        ));
                    }
                    Value::Signed(i64::from(n as u32))
                }
                (Value::Text(s), CastType::Boolean) => Value::Text(s),
                (Value::Text(s), CastType::IntArray | CastType::Int2Array) => {
                    let values = numeric_array_values(&Value::Text(s))?;
                    for value in &values {
                        if let Value::Signed(n) = value {
                            if if *target == CastType::Int2Array {
                                i16::try_from(*n).is_err()
                            } else {
                                i32::try_from(*n).is_err()
                            } {
                                return Err(ConnError::Session(
                                    "PG integer array conversion out of range".into(),
                                ));
                            }
                        }
                    }
                    Value::Text(array_text(values.into_iter()))
                }
                (Value::Text(s), CastType::Char) => Value::Text(s.chars().take(1).collect()),
                (Value::Signed(oid), CastType::NamespaceName) => {
                    let namespaces = execution.type_namespaces()?;
                    let name = namespaces.iter().find(|ns| {
                        if ns.name == "pg_catalog" {
                            oid == 11
                        } else {
                            namespace_oid(ns.id).is_ok_and(|id| id == oid)
                        }
                    });
                    Value::Text(
                        name.map_or_else(|| oid.to_string(), |ns| crate::pg_oid::quoted(&ns.name)),
                    )
                }
                (Value::Signed(oid), CastType::TypeName) => {
                    Value::Text(format_column_type(oid, None)?)
                }
                (Value::Text(name), CastType::Regproc) => {
                    if let Ok(oid) = name.trim().parse::<u32>() {
                        return Ok(Value::Signed(oid.into()));
                    }
                    if name.trim() == "-" {
                        return Ok(Value::Signed(0));
                    }
                    let parts = crate::pg_oid::name_parts(&name)?;
                    let name = match parts.as_slice() {
                        [name] => Some(name),
                        [schema, name] if schema == "pg_catalog" => Some(name),
                        _ => None,
                    };
                    Value::Signed(
                        name.and_then(|name| registered_function_oid(name))
                            .ok_or_else(|| {
                                ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                                    state: "42883",
                                    message: "registered function does not exist".into(),
                                    detail: None,
                                    hint: None,
                                    position: None,
                                })
                            })?,
                    )
                }
                (Value::Signed(oid), CastType::Varchar | CastType::Text)
                    if self.expr_type(inner).expect("validated cast").0
                        == crate::pg_result::CatalogColumnType::Regproc as u8 =>
                {
                    Value::Text(
                        registered_function_name(oid)
                            .map_or_else(|| oid.to_string(), str::to_owned),
                    )
                }
                (Value::Signed(0), CastType::ProcedureName) => Value::Text("-".into()),
                (Value::Signed(oid), CastType::ProcedureName) => {
                    let function = FUNCTION_INTROSPECTION
                        .iter()
                        .find(|f| f.oid == oid)
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    Value::Text(format!("{}({})", function.name, function.arguments))
                }
                (Value::Signed(0), CastType::OperatorName) => Value::Text("-".into()),
                (Value::Signed(_), CastType::OperatorName) => {
                    return Err(ConnError::UnsupportedCommand(0));
                }
                (Value::Signed(n), CastType::Smallint) => {
                    Value::Signed(i64::from(i16::try_from(n).map_err(|_| {
                        ConnError::Session("PG smallint conversion out of range".into())
                    })?))
                }
                (Value::Text(s), CastType::Smallint) => {
                    Value::Signed(i64::from(s.parse::<i16>().map_err(|_| {
                        ConnError::Session("invalid PG smallint value".into())
                    })?))
                }
                (Value::Signed(n), CastType::Integer) => {
                    Value::Signed(i64::from(i32::try_from(n).map_err(|_| {
                        ConnError::Session("PG integer conversion out of range".into())
                    })?))
                }
                (Value::Text(s), CastType::Integer) => Value::Signed(i64::from(
                    s.parse::<i32>()
                        .map_err(|_| ConnError::Session("invalid PG integer value".into()))?,
                )),
                (Value::Signed(n), CastType::Bigint) => Value::Signed(n),
                (Value::Signed(n), CastType::Oid | CastType::Regclass | CastType::Regproc) => {
                    Value::Signed(i64::from(u32::try_from(n).map_err(|_| {
                        ConnError::Session("PG oid conversion out of range".into())
                    })?))
                }
                (Value::Text(s), CastType::Oid) => Value::Signed(i64::from(
                    u32::try_from(
                        s.trim()
                            .parse::<i128>()
                            .map_err(|_| ConnError::Session("invalid PG oid input".into()))?,
                    )
                    .map_err(|_| ConnError::Session("PG oid conversion out of range".into()))?,
                )),
                (Value::Text(s), CastType::Regclass) => {
                    let snapshot = snapshot.ok_or_else(|| {
                        ConnError::Session("schema snapshot is unavailable".into())
                    })?;
                    let resolve = if matches!(inner.as_ref(), Expr::Text(_)) {
                        crate::pg_oid::resolve_in_path
                    } else {
                        crate::pg_oid::resolve_name_in_path
                    };
                    Value::Signed(i64::from(resolve(
                        &s,
                        database,
                        snapshot,
                        &self.relation_path,
                        &execution
                            .context
                            .pg_namespace_facts()
                            .transpose()?
                            .unwrap_or_default(),
                    )?))
                }
                (Value::Signed(n), CastType::Varchar | CastType::Text) => {
                    if self.expr_type(inner).expect("validated expression").0
                        == crate::pg_oid::REGCLASS_TYPE
                    {
                        let snapshot = snapshot.ok_or_else(|| {
                            ConnError::Session("schema snapshot is unavailable".into())
                        })?;
                        Value::Text(crate::pg_oid::display_in_path(
                            u32::try_from(n).map_err(|_| {
                                ConnError::Session("PG oid conversion out of range".into())
                            })?,
                            database,
                            snapshot,
                            &self.relation_path,
                            &execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default(),
                        )?)
                    } else {
                        Value::Text(n.to_string())
                    }
                }
                (Value::Text(s), CastType::InternalChar) if s.len() == 1 && s.is_ascii() => {
                    Value::Text(s)
                }
                (Value::Text(_), CastType::InternalChar) => {
                    return Err(ConnError::UnsupportedCommand(0));
                }
                (Value::Text(mut s), CastType::Name) => {
                    if s.len() > 63 {
                        let mut end = 63;
                        while !s.is_char_boundary(end) {
                            end -= 1;
                        }
                        s.truncate(end);
                    }
                    Value::Text(s)
                }
                (Value::Text(s), CastType::Varchar | CastType::Text) => Value::Text(s),
                (Value::Text(s), CastType::Bigint) => {
                    Value::Signed(s.parse().map_err(|_| {
                        ConnError::Session("catalog bigint conversion failed".into())
                    })?)
                }
                _ => return Err(ConnError::Session("unsupported catalog conversion".into())),
            },
            Expr::Call(path, args) => match path.last().unwrap().as_str() {
                "has_database_privilege" => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    if values.iter().any(|v| *v == Value::Null) {
                        return Ok(Value::Null);
                    }
                    let oids = values
                        .iter()
                        .map(|v| matches!(v, Value::Signed(_)))
                        .collect::<Vec<_>>();
                    let values = values
                        .into_iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            Value::Text(s) => Ok(Some(s)),
                            Value::Signed(n) => Ok(Some(n.to_string())),
                            _ => Err(database_identity_unavailable(
                                "invalid database privilege argument",
                            )),
                        })
                        .collect::<ConnResult<Vec<_>>>()?;
                    let facts = execution.database_facts()?;
                    let snapshot = snapshot.ok_or_else(|| {
                        database_identity_unavailable("database snapshot unavailable")
                    })?;
                    let databases = snapshot
                        .AllSchemas()
                        .into_iter()
                        .filter_map(|s| {
                            facts
                                .iter()
                                .find(|f| f.id == s.id)
                                .map(|f| (s.name.original.clone(), f.clone()))
                        })
                        .collect::<Vec<_>>();
                    let result = astersql_session::runtime::pg_has_database_privilege(
                        &databases,
                        &execution.role_facts()?,
                        &execution.session_identity()?.1,
                        &values,
                        &oids,
                    )
                    .map_err(crate::runtime::session_protocol_error)?;
                    result.map_or(Value::Null, |v| {
                        Value::Text(if v { "t" } else { "f" }.into())
                    })
                }
                "has_schema_privilege" => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    if values.iter().any(|v| *v == Value::Null) {
                        return Ok(Value::Null);
                    }
                    let oids = values
                        .iter()
                        .map(|v| matches!(v, Value::Signed(_)))
                        .collect::<Vec<_>>();
                    let values = values
                        .into_iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            Value::Text(s) => Ok(Some(s)),
                            Value::Signed(n) => Ok(Some(n.to_string())),
                            _ => Err(database_identity_unavailable(
                                "invalid database privilege argument",
                            )),
                        })
                        .collect::<ConnResult<Vec<_>>>()?;
                    let namespaces = execution.type_namespaces()?;
                    if namespaces.is_empty() {
                        return Err(database_identity_unavailable("namespace facts unavailable"));
                    }
                    let result = astersql_session::runtime::pg_has_schema_privilege(
                        &namespaces,
                        &execution.role_facts()?,
                        &execution.session_identity()?.1,
                        &values,
                        &oids,
                    )
                    .map_err(crate::runtime::session_protocol_error)?;
                    result.map_or(Value::Null, |v| Value::Text(v.to_string()))
                }
                name @ ("has_sequence_privilege"
                | "has_table_privilege"
                | "has_column_privilege"
                | "has_any_column_privilege") => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    if values.iter().any(|v| *v == Value::Null) {
                        return Ok(Value::Null);
                    }
                    let oids = values
                        .iter()
                        .map(|v| matches!(v, Value::Signed(_)))
                        .collect::<Vec<_>>();
                    let values = values
                        .into_iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            Value::Text(s) => Ok(Some(s)),
                            Value::Signed(n) => Ok(Some(n.to_string())),
                            _ => Err(database_identity_unavailable(
                                "invalid table privilege argument",
                            )),
                        })
                        .collect::<ConnResult<Vec<_>>>()?;
                    let facts = execution.table_privileges()?;
                    let result =
                        if name == "has_table_privilege" || name == "has_sequence_privilege" {
                            let function = if name == "has_sequence_privilege" {
                                astersql_session::runtime::pg_has_sequence_privilege
                            } else {
                                astersql_session::runtime::pg_has_table_privilege
                            };
                            function(
                                &facts.models,
                                &self.relation_path,
                                &facts.namespaces,
                                &execution.role_facts()?,
                                &execution.session_identity()?.1,
                                &values,
                                &oids,
                            )
                        } else {
                            astersql_session::runtime::pg_has_column_privilege(
                                &facts.models,
                                &self.relation_path,
                                &facts.namespaces,
                                &execution.role_facts()?,
                                &execution.session_identity()?.1,
                                &values,
                                &oids,
                                name == "has_any_column_privilege",
                            )
                        }
                        .map_err(crate::runtime::session_protocol_error)?;
                    result.map_or(Value::Null, |v| Value::Text(v.to_string()))
                }
                "has_function_privilege" => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    let oids = values
                        .iter()
                        .map(|v| matches!(v, Value::Signed(_)))
                        .collect::<Vec<_>>();
                    let values = values
                        .into_iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            Value::Signed(n) => Ok(Some(n.to_string())),
                            Value::Text(s) => Ok(Some(s)),
                            _ => Err(database_identity_unavailable(
                                "invalid type privilege argument",
                            )),
                        })
                        .collect::<ConnResult<Vec<_>>>()?;
                    let roles = execution.role_facts()?;
                    let namespaces = execution.type_namespaces()?;
                    let types = astersql_session::runtime::pg_function_facts(&namespaces, &roles);
                    let result = astersql_session::runtime::pg_has_function_privilege(
                        &types,
                        &self.relation_path,
                        &namespaces,
                        &roles,
                        &execution.session_identity()?.1,
                        &values,
                        &oids,
                    )
                    .map_err(crate::runtime::session_protocol_error)?;
                    result.map_or(Value::Null, |v| {
                        Value::Text(if v { "t" } else { "f" }.into())
                    })
                }
                "has_type_privilege" => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    let oids = values
                        .iter()
                        .map(|v| matches!(v, Value::Signed(_)))
                        .collect::<Vec<_>>();
                    let values = values
                        .into_iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            Value::Signed(n) => Ok(Some(n.to_string())),
                            Value::Text(s) => Ok(Some(s)),
                            _ => Err(database_identity_unavailable(
                                "invalid type privilege argument",
                            )),
                        })
                        .collect::<ConnResult<Vec<_>>>()?;
                    let roles = execution.role_facts()?;
                    let namespaces = execution.type_namespaces()?;
                    let types = astersql_session::runtime::pg_type_facts(&namespaces, &roles);
                    let result = astersql_session::runtime::pg_has_type_privilege(
                        &types,
                        &self.relation_path,
                        &namespaces,
                        &roles,
                        &execution.session_identity()?.1,
                        &values,
                        &oids,
                    )
                    .map_err(crate::runtime::session_protocol_error)?;
                    result.map_or(Value::Null, |v| Value::Text(v.to_string()))
                }
                "pg_has_role" => {
                    let mut values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    if values.iter().any(|v| *v == Value::Null) {
                        return Ok(Value::Null);
                    }
                    if values.len() == 2 {
                        values.insert(0, Value::Text(execution.session_identity()?.1));
                    }
                    let facts = execution.role_facts()?;
                    let resolve = |value: &Value| -> ConnResult<Option<i64>> {
                        match value {
                            Value::Signed(oid) => Ok(Some(*oid)),
                            Value::Text(name) => facts
                                .iter()
                                .find(|f| f.name == *name)
                                .map(|f| Some(f.oid))
                                .ok_or_else(|| {
                                    ConnError::PgFunction(
                                        astersql_session::runtime::PgFunctionError {
                                            state: "42704",
                                            message: "role does not exist".into(),
                                            detail: None,
                                            hint: None,
                                            position: None,
                                        },
                                    )
                                }),
                            _ => Err(database_identity_unavailable(
                                "unsupported role identity type",
                            )),
                        }
                    };
                    let (Some(member), Some(role)) = (resolve(&values[0])?, resolve(&values[1])?)
                    else {
                        return Ok(Value::Null);
                    };
                    let Value::Text(privileges) = &values[2] else {
                        return Err(database_identity_unavailable("role privilege must be text"));
                    };
                    let mut result = false;
                    for privilege in privileges.split(',') {
                        let privilege = privilege.trim().to_ascii_uppercase();
                        let mode = if let Some(base) = privilege
                            .strip_suffix(" WITH ADMIN OPTION")
                            .or_else(|| privilege.strip_suffix(" WITH GRANT OPTION"))
                        {
                            if !matches!(base, "MEMBER" | "USAGE" | "SET") {
                                return Err(invalid_role_privilege());
                            }
                            "ADMIN"
                        } else if matches!(privilege.as_str(), "MEMBER" | "USAGE" | "SET") {
                            privilege.as_str()
                        } else {
                            return Err(invalid_role_privilege());
                        };
                        result |= astersql_session::runtime::pg_role_reachable(
                            &facts, member, role, mode,
                        )
                        .map_err(|_| {
                            database_identity_unavailable("native membership options are unknown")
                        })?;
                    }
                    Value::Text(if result { "t" } else { "f" }.into())
                }
                name @ ("obj_description" | "col_description" | "shobj_description") => {
                    match (evaluate(&args[0])?, evaluate(&args[1])?) {
                        (Value::Null, _) | (_, Value::Null) => Value::Null,
                        (oid @ Value::Signed(_), target) => {
                            let (catalog, subid) = match (name, target) {
                                ("obj_description" | "shobj_description", Value::Text(catalog)) => {
                                    (catalog, 0)
                                }
                                ("col_description", Value::Signed(column)) => {
                                    ("pg_class".into(), column)
                                }
                                _ => unreachable!("validated comment function arguments"),
                            };
                            let Some((_, classoid)) = crate::pg_oid::SYSTEM_RELATIONS
                                .iter()
                                .find(|(name, _)| *name == catalog)
                            else {
                                return Ok(Value::Null);
                            };
                            // Reuse the provider's real comments, stable attribute slots,
                            // execution snapshot, materialization limit and work budget.
                            // A provider failure must propagate instead of becoming NULL.
                            // Shared comments use their own provider in every database.
                            let relation = if name == "shobj_description" {
                                "pg_shdescription"
                            } else {
                                "pg_description"
                            };
                            if !execution.providers.borrow().contains_key(relation) {
                                let mut rows = self.provider_rows(
                                    relation,
                                    execution.context,
                                    execution.snapshot.as_ref(),
                                    database,
                                    execution.cancel,
                                    execution,
                                )?;
                                for row in &mut rows {
                                    row.resize(CATALOG_ROW_WIDTH, Value::Null);
                                }
                                let rows = execution.materialize(rows)?;
                                execution
                                    .providers
                                    .borrow_mut()
                                    .insert(relation.into(), rows);
                            }
                            let rows = execution.providers.borrow()[relation].clone();
                            let slot = |name| {
                                description_column(relation, name)
                                    .expect("registered description column")
                                    .0
                            };
                            let (object_slot, class_slot, subid_slot, text_slot) = (
                                slot("objoid"),
                                slot("classoid"),
                                (relation == "pg_description").then(|| slot("objsubid")),
                                slot("description"),
                            );
                            let mut description = Value::Null;
                            for row in rows.iter() {
                                execution.comparison()?;
                                if row[object_slot] == oid
                                    && row[class_slot] == Value::Signed(i64::from(*classoid))
                                    && subid_slot
                                        .is_none_or(|slot| row[slot] == Value::Signed(subid))
                                {
                                    description = row[text_slot].clone();
                                    break;
                                }
                            }
                            description
                        }
                        _ => unreachable!("validated comment function OID"),
                    }
                }
                name
                @ ("pg_table_is_visible" | "pg_type_is_visible" | "pg_function_is_visible") => {
                    if let Some(function) = astersql_session::runtime::pg_extension_declarations(
                        &execution.type_namespaces()?,
                    )
                    .into_iter()
                    .find(|f| {
                        f.namespace_name == "pg_catalog" && f.name == name && f.arguments == [26]
                    }) {
                        let namespaces = execution.type_namespaces()?;
                        let roles = execution.role_facts()?;
                        let functions =
                            astersql_session::runtime::pg_function_facts(&namespaces, &roles);
                        let allowed = astersql_session::runtime::pg_has_function_privilege(
                            &functions,
                            &self.relation_path,
                            &namespaces,
                            &roles,
                            &execution.session_identity()?.1,
                            &[Some(function.oid.to_string()), Some("EXECUTE".into())],
                            &[true, false],
                        )
                        .map_err(crate::runtime::session_protocol_error)?;
                        if allowed != Some(true) {
                            return Err(ConnError::PgFunction(
                                astersql_session::runtime::PgFunctionError {
                                    state: "42501",
                                    message: "permission denied for function".into(),
                                    detail: None,
                                    hint: None,
                                    position: None,
                                },
                            ));
                        }
                    }
                    match evaluate(&args[0])? {
                        Value::Null => Value::Null,
                        Value::Signed(oid) => {
                            // Visibility catalogs identify OID/name/namespace in slots 0/1/2.
                            // Reuse the bounded provider and snapshot of an explicit query;
                            // Name visibility is independent of object execution/usage ACLs.
                            let catalog = match name {
                                "pg_type_is_visible" => "pg_type",
                                "pg_function_is_visible" => "pg_proc",
                                _ => "pg_class",
                            };
                            if !execution.providers.borrow().contains_key(catalog) {
                                let mut rows = self.provider_rows(
                                    catalog,
                                    execution.context,
                                    execution.snapshot.as_ref(),
                                    database,
                                    execution.cancel,
                                    execution,
                                )?;
                                for row in &mut rows {
                                    row.resize(CATALOG_ROW_WIDTH, Value::Null);
                                }
                                let rows = execution.materialize(rows)?;
                                execution
                                    .providers
                                    .borrow_mut()
                                    .insert(catalog.into(), rows);
                            }
                            let rows = execution.providers.borrow()[catalog].clone();
                            let mut target = None;
                            for row in rows.iter() {
                                execution.comparison()?;
                                if row[0] == Value::Signed(oid) {
                                    target = Some(row);
                                    break;
                                }
                            }
                            let Some(target) = target else {
                                return Ok(Value::Null);
                            };
                            let namespaces = execution.type_namespaces()?;
                            let mut path = self.relation_path.clone();
                            if !path.iter().any(|s| s == "pg_catalog") {
                                path.insert(0, "pg_catalog".into());
                            }
                            let mut visible = false;
                            'search: for schema in path {
                                // PostgreSQL never searches a temporary namespace for functions.
                                if name == "pg_function_is_visible"
                                    && (schema == "pg_temp" || schema.starts_with("pg_temp_"))
                                {
                                    continue;
                                }
                                let namespace = if schema == "pg_catalog" {
                                    Some(11)
                                } else {
                                    namespaces
                                        .iter()
                                        .find(|n| n.name == schema && n.usage)
                                        .map(|n| crate::pg_oid::namespace_oid(n.id).map(i64::from))
                                        .transpose()?
                                };
                                let Some(namespace) = namespace else {
                                    continue;
                                };
                                for row in rows.iter() {
                                    execution.comparison()?;
                                    // pg_proc slot 8 is the declared input OID vector.
                                    // Different overloads must not mask one another.
                                    if row[1] == target[1]
                                        && row[2] == Value::Signed(namespace)
                                        && (name != "pg_function_is_visible" || row[8] == target[8])
                                    {
                                        visible = row[0] == target[0];
                                        break 'search;
                                    }
                                }
                            }
                            Value::Text(visible.to_string())
                        }
                        _ => unreachable!("validated visibility OID"),
                    }
                }
                "to_regclass" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Text(input) => {
                        let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                        match crate::pg_oid::resolve_in_path(
                            &input,
                            database,
                            snapshot,
                            &self.relation_path,
                            &execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default(),
                        ) {
                            Ok(oid) => Value::Signed(i64::from(oid)),
                            Err(error)
                                if matches!(
                                    crate::pg_conn::sqlstate(&error),
                                    "42P01" | "42602" | "22003"
                                ) =>
                            {
                                Value::Null
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    _ => unreachable!("validated to_regclass input"),
                },
                "pg_get_serial_sequence" => match (evaluate(&args[0])?, evaluate(&args[1])?) {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (Value::Text(relation), Value::Text(column)) => {
                        let snapshot = snapshot.ok_or_else(|| {
                            ConnError::Session("schema snapshot is unavailable".into())
                        })?;
                        let oid = crate::pg_oid::resolve_in_path(
                            &relation,
                            database,
                            snapshot,
                            &self.relation_path,
                            &execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default(),
                        )?;
                        let tables = snapshot
                            .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                            .map_err(|e| ConnError::Session(e.to_string()))?;
                        let model = tables.iter().find_map(|table| {
                            table.model_meta.as_ref().filter(|model| {
                                crate::pg_oid::table_oid(model.ID).ok() == Some(oid)
                                    && model.State == astersql_meta_model::StatePublic
                            })
                        });
                        let column = model
                            .and_then(|model| {
                                model.Columns.iter().find(|col| {
                                    col.Name.O == column
                                        && col.State == astersql_meta_model::StatePublic
                                        && !col.Hidden
                                })
                            })
                            .ok_or_else(|| {
                                ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
                                    state: "42703",
                                    message: "column does not exist in the specified relation"
                                        .into(),
                                    detail: None,
                                    hint: None,
                                    position: None,
                                })
                            })?;
                        let model = model.expect("column belongs to the resolved relation");
                        // Both dependency kinds use durable IDs, never defaults or native
                        // AUTO_INCREMENT. Resolve within this database's execution snapshot.
                        let identity = column.PostgreSQLIdentity.as_ref().map(|i| i.SequenceID);
                        let mut sequence = None;
                        for table in &tables {
                            execution.comparison()?;
                            let Some(candidate) = table.model_meta.as_ref() else {
                                return Err(ConnError::UnsupportedCommand(0));
                            };
                            if identity.map_or(
                                candidate.PostgreSQLSequenceOwner == Some((model.ID, column.ID)),
                                |id| id == candidate.ID,
                            ) {
                                if candidate.State != astersql_meta_model::StatePublic
                                    || candidate.Sequence.is_none()
                                    || candidate.DBID != model.DBID
                                {
                                    return Err(ConnError::UnsupportedCommand(0));
                                }
                                sequence = Some(candidate);
                                break;
                            }
                        }
                        if identity.is_some() && sequence.is_none() {
                            return Err(ConnError::UnsupportedCommand(0));
                        }
                        if let Some(sequence) = sequence {
                            let namespaces = execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default();
                            let (schema, name) = match &sequence.PostgreSQLNamespace {
                                Some((id, name)) => (
                                    namespaces
                                        .iter()
                                        .find(|fact| fact.id == *id)
                                        .map(|fact| fact.name.as_str())
                                        .ok_or(ConnError::UnsupportedCommand(0))?,
                                    name.as_str(),
                                ),
                                None => ("public", sequence.Name.O.as_str()),
                            };
                            Value::Text(format!(
                                "{}.{}",
                                crate::pg_oid::quoted(schema),
                                crate::pg_oid::quoted(name)
                            ))
                        } else {
                            Value::Null
                        }
                    }
                    _ => unreachable!("validated serial sequence arguments"),
                },
                name @ ("translate" | "replace") => match (
                    evaluate(&args[0])?,
                    evaluate(&args[1])?,
                    evaluate(&args[2])?,
                ) {
                    (Value::Null, _, _) | (_, Value::Null, _) | (_, _, Value::Null) => Value::Null,
                    (Value::Text(text), Value::Text(from), Value::Text(to)) => {
                        if name == "replace" {
                            if from.is_empty() {
                                return Ok(Value::Text(text));
                            }
                            let growth = to.len().saturating_sub(from.len());
                            if growth > 0
                                && text.len().saturating_add(
                                    text.matches(&from).count().saturating_mul(growth),
                                ) > MAX_CATALOG_AGGREGATE_BYTES
                            {
                                return Err(database_identity_unavailable(
                                    "catalog replace result exceeds the text limit",
                                ));
                            }
                            return Ok(Value::Text(text.replace(&from, &to)));
                        }
                        let mut replacements = std::collections::HashMap::new();
                        let mut to = to.chars();
                        for c in from.chars() {
                            execution.comparison()?;
                            let replacement = to.next();
                            // PostgreSQL uses the first occurrence in `from`.
                            replacements.entry(c).or_insert(replacement);
                        }
                        let mut translated = String::new();
                        for c in text.chars() {
                            execution.comparison()?;
                            match replacements.get(&c) {
                                Some(Some(replacement)) => translated.push(*replacement),
                                Some(None) => {}
                                None => translated.push(c),
                            }
                        }
                        Value::Text(translated)
                    }
                    _ => unreachable!("validated translate arguments"),
                },
                "session_user" | "current_user" | "current_role" => {
                    let (login, actor) = execution.session_identity()?;
                    Value::Text(if path.last().unwrap() == "session_user" {
                        login
                    } else {
                        actor
                    })
                }
                "pg_is_in_recovery" => Value::Text("false".into()),
                "txid_current" => {
                    let xid = match execution.pg_xid.get() {
                        Some(xid) => xid,
                        None => {
                            let xid = execution.context.pg_transaction_xid()?;
                            execution.pg_xid.set(Some(xid));
                            xid
                        }
                    };
                    Value::Signed(i64::from(xid))
                }
                "chr" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Signed(code) => Value::Text(
                        u32::try_from(code)
                            .ok()
                            .filter(|c| *c != 0)
                            .and_then(char::from_u32)
                            .ok_or_else(|| ConnError::Session("invalid character code".into()))?
                            .to_string(),
                    ),
                    _ => unreachable!("validated chr"),
                },
                "btrim" => match (evaluate(&args[0])?, evaluate(&args[1])?) {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (Value::Text(input), Value::Text(characters)) => {
                        let characters: std::collections::HashSet<_> = characters.chars().collect();
                        Value::Text(input.trim_matches(|c| characters.contains(&c)).to_owned())
                    }
                    _ => unreachable!("validated btrim"),
                },
                "pg_indexam_has_property" => match evaluate(&args[0])? {
                    Value::Signed(BTREE_ACCESS_METHOD) => Value::Text("true".into()),
                    _ => Value::Null,
                },
                "nullif" => {
                    let left = evaluate(&args[0])?;
                    if left == evaluate(&args[1])? {
                        Value::Null
                    } else {
                        left
                    }
                }
                "current_database" | "current_catalog" => {
                    if database.is_empty()
                        || !snapshot.is_some_and(|s| {
                            s.AllSchemas().iter().any(|d| d.name.original == database)
                        })
                    {
                        return Err(database_identity_unavailable(
                            "PostgreSQL current database identity is unavailable",
                        ));
                    }
                    Value::Text(database.into())
                }
                "current_schemas" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Text(include_implicit) => {
                        let mut path = self.relation_path.clone();
                        if matches!(include_implicit.as_str(), "true" | "t") {
                            if !path.iter().any(|name| name == "pg_catalog") {
                                path.insert(0, "pg_catalog".into());
                            }
                            let facts = execution.type_namespaces()?;
                            if let Some(temp) =
                                facts.iter().find(|fact| fact.name.starts_with("pg_temp_"))
                                && !path.contains(&temp.name)
                            {
                                path.insert(0, temp.name.clone());
                            }
                        }
                        Value::Text(array_text(path.into_iter().map(Value::Text)))
                    }
                    _ => unreachable!("validated current_schemas argument"),
                },
                "current_schema" => self
                    .current_schema
                    .as_ref()
                    .map_or(Value::Null, |s| Value::Text(s.clone())),
                "pg_get_statisticsobjdef_columns" => {
                    // A missing extended statistics object has no definition.
                    evaluate(&Expr::Cast(Box::new(args[0].clone()), CastType::Oid))?;
                    Value::Null
                }
                "pg_relation_is_publishable" => {
                    let arg = Expr::Cast(Box::new(args[0].clone()), CastType::Regclass);
                    let Value::Signed(oid) = evaluate(&arg)? else {
                        return Ok(Value::Null);
                    };
                    let snapshot = snapshot.ok_or(ConnError::UnsupportedCommand(0))?;
                    Value::Text(
                        class_rows(snapshot, database)?
                            .iter()
                            .any(|row| {
                                row[0] == Value::Signed(oid)
                                    && row[2] != Value::Signed(11)
                                    && row[3] == Value::Text("r".into())
                                    && row[7] == Value::Text("p".into())
                                    && row[15] == Value::Signed(HEAP_ACCESS_METHOD)
                            })
                            .to_string(),
                    )
                }
                "array_upper" => {
                    let array = evaluate(&args[0])?;
                    let dimension = evaluate(&args[1])?;
                    if self.expr_type(&args[0]).expect("validated array").0
                        == crate::pg_result::CatalogColumnType::NameArray as u8
                    {
                        return match (array, dimension) {
                            (Value::Text(text), Value::Signed(1)) => {
                                let values = crate::pg_result::catalog_array_items(&text)
                                    .map_err(|error| ConnError::Session(error.to_string()))?;
                                Ok(if values.is_empty() {
                                    Value::Null
                                } else {
                                    Value::Signed(values.len() as i64)
                                })
                            }
                            _ => Ok(Value::Null),
                        };
                    }
                    let length = numeric_array_values(&array)?.len();
                    if length == 0 || dimension != Value::Signed(1) {
                        Value::Null
                    } else {
                        let input = match &args[0] {
                            Expr::Cast(input, CastType::Int2Array | CastType::IntArray) => {
                                input.as_ref()
                            }
                            input => input,
                        };
                        let code = self.expr_type(input).expect("validated array").0;
                        use crate::pg_result::CatalogColumnType::{Int2Vector, OidVector};
                        Value::Signed(
                            length as i64
                                - i64::from(code == Int2Vector as u8 || code == OidVector as u8),
                        )
                    }
                }
                "pg_encoding_to_char" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Signed(6) => Value::Text("UTF8".into()),
                    _ => {
                        return Err(database_identity_unavailable(
                            "unsupported PostgreSQL encoding",
                        ));
                    }
                },
                "array_length" | "array_to_string" => {
                    match (evaluate(&args[0])?, evaluate(&args[1])?) {
                        (Value::Null, _) | (_, Value::Null) => Value::Null,
                        (Value::Text(text), argument) => {
                            let values = crate::pg_result::catalog_array_items(&text)
                                .map_err(|error| ConnError::Session(error.to_string()))?;
                            match argument {
                                Value::Signed(1) if !values.is_empty() => {
                                    Value::Signed(values.len() as i64)
                                }
                                Value::Signed(_) => Value::Null,
                                Value::Text(delimiter) => Value::Text(
                                    values
                                        .into_iter()
                                        .flatten()
                                        .collect::<Vec<_>>()
                                        .join(&delimiter),
                                ),
                                _ => unreachable!("validated array function argument"),
                            }
                        }
                        _ => unreachable!("validated catalog array"),
                    }
                }
                "pg_get_userbyid" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Signed(oid) => execution.role_name(oid)?,
                    _ => unreachable!("validated role OID"),
                },
                "pg_get_function_arguments"
                | "pg_get_function_identity_arguments"
                | "pg_get_function_arg_default"
                | "pg_get_function_result"
                | "pg_get_function_sqlbody" => {
                    let namespaces = execution.type_namespaces()?;
                    let function_oid =
                        astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES
                            .iter()
                            .find(|(_, n)| *n == path.last().unwrap().as_str())
                            .unwrap()
                            .0;
                    let allowed = astersql_session::runtime::pg_has_function_privilege(
                        &execution.function_privileges()?,
                        &self.relation_path,
                        &namespaces,
                        &execution.role_facts()?,
                        &execution.session_identity()?.1,
                        &[Some(function_oid.to_string()), Some("EXECUTE".into())],
                        &[true, false],
                    )
                    .map_err(crate::runtime::session_protocol_error)?;
                    if allowed != Some(true) {
                        return Err(ConnError::PgFunction(
                            astersql_session::runtime::PgFunctionError {
                                state: "42501",
                                message: "permission denied for function".into(),
                                detail: None,
                                hint: None,
                                position: None,
                            },
                        ));
                    }
                    let value = evaluate(&args[0])?;
                    if value == Value::Null {
                        return Ok(Value::Null);
                    }
                    let Value::Signed(oid) = value else {
                        unreachable!("validated function oid");
                    };
                    let name = path.last().unwrap().as_str();
                    if let Some(definition) =
                        astersql_session::runtime::pg_sql_function_definitions(&namespaces)
                            .find(|f| f.oid == oid)
                    {
                        let spec = &definition.spec;
                        return match name {
                            "pg_get_function_arguments" | "pg_get_function_identity_arguments" => {
                                let ty = format_column_type(spec.argument_type.into(), None)?;
                                Ok(Value::Text(match &spec.argument_name {
                                    Some(name) => {
                                        // PostgreSQL's deparser quotes '$' even though
                                        // it can appear in an unquoted identifier.
                                        let name = if name.contains('$') {
                                            format!("\"{}\"", name.replace('"', "\"\""))
                                        } else {
                                            crate::pg_oid::quoted(name)
                                        };
                                        format!("{name} {ty}")
                                    }
                                    None => ty,
                                }))
                            }
                            "pg_get_function_result" => Ok(Value::Text(format_column_type(
                                spec.return_type.into(),
                                None,
                            )?)),
                            "pg_get_function_arg_default" => {
                                evaluate(&args[1])?;
                                Ok(Value::Null)
                            }
                            // LANGUAGE SQL string bodies are stored in prosrc.
                            _ => Ok(Value::Null),
                        };
                    }
                    let function = FUNCTION_INTROSPECTION
                        .iter()
                        .find(|function| function.oid == oid)
                        .ok_or(ConnError::UnsupportedCommand(0))?;
                    match name {
                        "pg_get_function_arguments" | "pg_get_function_identity_arguments" => {
                            Value::Text(function.arguments.into())
                        }
                        "pg_get_function_arg_default" => {
                            evaluate(&args[1])?;
                            Value::Null
                        }
                        "pg_get_function_result" => Value::Text(function.result.into()),
                        // Native PG adapter primitives have no SQL-language body.
                        _ => Value::Null,
                    }
                }
                "pg_get_viewdef" => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    if values.contains(&Value::Null) {
                        return Ok(Value::Null);
                    }
                    let oid = match &values[0] {
                        Value::Signed(oid) => *oid,
                        Value::Text(name) => i64::from(crate::pg_oid::resolve_in_path(
                            name,
                            database,
                            snapshot.ok_or_else(|| {
                                ConnError::Session("schema snapshot is unavailable".into())
                            })?,
                            &self.relation_path,
                            &execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default(),
                        )?),
                        _ => unreachable!("validated view identity"),
                    };
                    let snapshot = snapshot.ok_or_else(|| {
                        ConnError::Session("schema snapshot is unavailable".into())
                    })?;
                    let mut definition = Value::Null;
                    if let Some(schema) = snapshot
                        .AllSchemas()
                        .into_iter()
                        .find(|s| s.name.lower == database.to_lowercase())
                    {
                        for table in snapshot
                            .SchemaTableInfos(&schema.name)
                            .map_err(|e| ConnError::Session(e.to_string()))?
                        {
                            execution.comparison()?;
                            let model = table
                                .model_meta
                                .as_ref()
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if model.State == astersql_meta_model::StatePublic
                                && i64::from(crate::pg_oid::table_oid(model.ID)?) == oid
                            {
                                if let Some(view) = &model.View {
                                    crate::pg_name::stored_view_select(&view.SelectStmt).map_err(
                                        |_| {
                                            database_identity_unavailable(
                                                "invalid stored view source",
                                            )
                                        },
                                    )?;
                                    let bound = model.PostgreSQLView.as_ref().ok_or_else(|| {
                                        database_identity_unavailable(
                                            "view has no bound PostgreSQL definition",
                                        )
                                    })?;
                                    let tables =
                                        snapshot.SchemaTableInfos(&schema.name).map_err(|e| {
                                            database_identity_unavailable(&e.to_string())
                                        })?;
                                    let base = bound.RelationID.and_then(|id| {
                                        tables
                                            .iter()
                                            .filter_map(|t| t.model_meta.as_deref())
                                            .find(|t| t.ID == id)
                                    });
                                    let facts = execution
                                        .context
                                        .pg_namespace_facts()
                                        .transpose()?
                                        .unwrap_or_default();
                                    let namespace =
                                        match base.and_then(|t| t.PostgreSQLNamespace.as_ref()) {
                                            Some((id, _)) => facts
                                                .iter()
                                                .find(|f| f.id == *id)
                                                .map(|f| f.name.as_str())
                                                .ok_or_else(|| {
                                                    database_identity_unavailable(
                                                        "view namespace is unavailable",
                                                    )
                                                })?,
                                            None => "public",
                                        };
                                    definition = Value::Text(
                                        bound.render(model, base, namespace, false).ok_or_else(
                                            || {
                                                database_identity_unavailable(
                                                    "view binding is unavailable or incompatible",
                                                )
                                            },
                                        )?,
                                    );
                                }
                                break;
                            }
                        }
                    }
                    definition
                }
                "pg_get_indexdef" | "pg_get_constraintdef" => {
                    let values = args.iter().map(evaluate).collect::<ConnResult<Vec<_>>>()?;
                    if values.contains(&Value::Null) {
                        return Ok(Value::Null);
                    }
                    let Value::Signed(oid) = values[0] else {
                        unreachable!("validated oid");
                    };
                    let provider = if path.last().unwrap() == "pg_get_indexdef" {
                        "pg_index"
                    } else {
                        "pg_constraint"
                    };
                    let fallback;
                    let providers = execution.providers.borrow();
                    let rows = if let Some(rows) = providers.get(provider) {
                        rows.as_slice()
                    } else {
                        fallback = index_constraint_rows(
                            provider,
                            snapshot.ok_or_else(|| {
                                ConnError::Session("schema snapshot is unavailable".into())
                            })?,
                            database,
                            execution.cancel,
                            &execution
                                .context
                                .pg_namespace_facts()
                                .transpose()?
                                .unwrap_or_default(),
                        )?;
                        fallback.as_slice()
                    };
                    let mut result = Value::Null;
                    for row in rows {
                        execution.comparison()?;
                        if row[0] != Value::Signed(oid) {
                            continue;
                        }
                        result = row[21].clone();
                        if let [_, Value::Signed(position), _] = values.as_slice() {
                            if *position != 0 {
                                result = match &row[22] {
                                    Value::Text(columns) => usize::try_from(*position)
                                        .ok()
                                        .and_then(|n| n.checked_sub(1))
                                        .and_then(|n| columns.split('\0').nth(n))
                                        .map_or_else(
                                            || Value::Text(String::new()),
                                            |name| Value::Text(name.into()),
                                        ),
                                    _ => Value::Null,
                                };
                            }
                        }
                        break;
                    }
                    result
                }
                "pg_get_partkeydef" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Signed(oid) => {
                        let snapshot = snapshot.ok_or_else(|| {
                            ConnError::Session("schema snapshot is unavailable".into())
                        })?;
                        let mut key = Value::Null;
                        let tables = snapshot
                            .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
                            .map_err(|e| ConnError::Session(e.to_string()))?;
                        for table in tables {
                            if i64::from(crate::pg_oid::table_oid(table.id)?) != oid {
                                continue;
                            }
                            let model = table
                                .model_meta
                                .as_ref()
                                .ok_or(ConnError::UnsupportedCommand(0))?;
                            if let Some(partition) = model.GetPartitionInfo() {
                                let columns = if partition.Columns.is_empty() {
                                    let column = partition.Expr.trim().trim_matches('`');
                                    if column.is_empty()
                                        || !column.chars().all(|c| c.is_alphanumeric() || c == '_')
                                    {
                                        return Err(ConnError::UnsupportedCommand(0));
                                    }
                                    pg_identifier(column)
                                } else {
                                    partition
                                        .Columns
                                        .iter()
                                        .map(|c| pg_identifier(&c.O))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                };
                                key = Value::Text(format!("{} ({columns})", partition.Type));
                            }
                            break;
                        }
                        key
                    }
                    _ => unreachable!("validated partition key"),
                },
                "format_type" => match (evaluate(&args[0])?, evaluate(&args[1])?) {
                    (Value::Null, _) => Value::Null,
                    (Value::Signed(oid), modifier) => Value::Text(format_column_type(
                        oid,
                        match modifier {
                            Value::Signed(n) => Some(n),
                            Value::Null => None,
                            _ => unreachable!(),
                        },
                    )?),
                    _ => unreachable!("validated format_type"),
                },
                "pg_get_expr" => {
                    let expression = evaluate(&args[0])?;
                    let relation = evaluate(&args[1])?;
                    let pretty = if args.len() == 3 {
                        evaluate(&args[2])?
                    } else {
                        Value::Text("false".into())
                    };
                    match (expression, relation, pretty) {
                        (Value::Null, _, _) | (_, Value::Null, _) | (_, _, Value::Null) => {
                            Value::Null
                        }
                        (Value::Text(tree), Value::Signed(relation), _) => {
                            Value::Text(if tree.starts_with("{OPEXPR ") {
                                deparse_generated_tree(
                                    &tree,
                                    relation,
                                    snapshot.ok_or(ConnError::UnsupportedCommand(0))?,
                                    database,
                                )?
                            } else {
                                deparse_default_tree(&tree)?
                            })
                        }
                        _ => return Err(ConnError::UnsupportedCommand(0)),
                    }
                }
                "age" => match evaluate(&args[0])? {
                    Value::Null => Value::Null,
                    Value::Signed(n) => {
                        let xid = u32::try_from(n)
                            .map_err(|_| ConnError::Session("invalid PostgreSQL XID".into()))?;
                        let age = if xid < 3 {
                            i32::MAX
                        } else {
                            let reference = match execution.pg_age_reference.get() {
                                Some(reference) => reference,
                                None => {
                                    let reference = execution.context.pg_age_reference()?;
                                    execution.pg_age_reference.set(Some(reference));
                                    reference
                                }
                            };
                            reference.wrapping_sub(xid) as i32
                        };
                        Value::Signed(i64::from(age))
                    }
                    _ => return Err(ConnError::UnsupportedCommand(0)),
                },
                _ => unreachable!("validated function"),
            },
            Expr::Regex(value, pattern) => match (evaluate(value)?, evaluate(pattern)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Text(value), Value::Text(pattern)) => {
                    Value::Text(execution.regex_match(&value, pattern)?.to_string())
                }
                _ => unreachable!("validated regex operands"),
            },
            Expr::Like(value, pattern) => match (evaluate(value)?, evaluate(pattern)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Text(value), Value::Text(pattern)) => {
                    Value::Text(catalog_like(&value, &pattern)?.to_string())
                }
                _ => unreachable!("validated LIKE operands"),
            },
            Expr::Equal(left, right) => {
                if let Some((is_left, literal)) = self
                    .oid_array_literal(left, right)
                    .expect("validated catalog equality")
                {
                    let value = evaluate(if is_left { right } else { left })?;
                    return if value == Value::Null {
                        Ok(Value::Null)
                    } else {
                        Ok(Value::Text(
                            (numeric_array_values(&value)? == literal).to_string(),
                        ))
                    };
                }
                let pair = self
                    .oid_literal_pair(left, right)
                    .expect("validated catalog equality");
                let values = match pair {
                    Some((true, oid)) => (Value::Signed(oid), evaluate(right)?),
                    Some((false, oid)) => (evaluate(left)?, Value::Signed(oid)),
                    None => (evaluate(left)?, evaluate(right)?),
                };
                match values {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (left, right) => Value::Text((left == right).to_string()),
                }
            }
            Expr::Compare(left, op, right) => match (evaluate(left)?, evaluate(right)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (left, right) => {
                    let order = match (left, right) {
                        (Value::Signed(a), Value::Signed(b)) => a.cmp(&b),
                        (Value::Text(a), Value::Text(b)) => a.cmp(&b),
                        _ => unreachable!("validated comparison types"),
                    };
                    use crate::pg_catalog_query::CompareOp::*;
                    Value::Text(
                        match op {
                            NotEqual => !order.is_eq(),
                            Less => order.is_lt(),
                            LessEqual => !order.is_gt(),
                            Greater => order.is_gt(),
                            GreaterEqual => !order.is_lt(),
                        }
                        .to_string(),
                    )
                }
            },
            Expr::In(inner, values) => {
                let value = evaluate(inner)?;
                let mut unknown = !values.is_empty() && matches!(value, Value::Null);
                let mut found = false;
                for item in values {
                    execution.comparison()?;
                    let item = evaluate(item)?;
                    if matches!(item, Value::Null) {
                        unknown = true;
                    } else if !matches!(value, Value::Null) && value == item {
                        found = true;
                        break;
                    }
                }
                if found {
                    Value::Text("true".into())
                } else if unknown {
                    Value::Null
                } else {
                    Value::Text("false".into())
                }
            }
            Expr::InSubquery(_, _) => unreachable!("materialized subquery"),
            Expr::Not(inner) => match evaluate(inner)? {
                Value::Null => Value::Null,
                Value::Text(value) => Value::Text((value != "true").to_string()),
                _ => unreachable!("validated predicate"),
            },
            Expr::IsNull(inner) => Value::Text(matches!(evaluate(inner)?, Value::Null).to_string()),
            Expr::Or(left, right) => match (evaluate(left)?, evaluate(right)?) {
                (Value::Text(left), _) if left == "true" => Value::Text("true".into()),
                (_, Value::Text(right)) if right == "true" => Value::Text("true".into()),
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                _ => Value::Text("false".into()),
            },
            Expr::And(left, right) => match (evaluate(left)?, evaluate(right)?) {
                (Value::Text(left), _) if left == "false" => Value::Text("false".into()),
                (_, Value::Text(right)) if right == "false" => Value::Text("false".into()),
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                _ => Value::Text("true".into()),
            },
            Expr::NotNull(inner) => {
                Value::Text((!matches!(evaluate(inner)?, Value::Null)).to_string())
            }
            Expr::Case { condition, yes, no } => {
                if matches!(evaluate(condition)?, Value::Text(s) if s == "true") {
                    evaluate(yes)?
                } else {
                    evaluate(no)?
                }
            }
        })
    }
    fn project(
        &self,
        rows: Vec<Vec<Value>>,
        execution: &Execution<'_>,
        display: bool,
    ) -> ConnResult<Vec<Vec<Value>>> {
        // Check referenced option sources before LIMIT and predicate short-circuiting.
        // A safe base identity restriction still excludes unrelated legacy objects.
        let mut option_columns = Vec::new();
        visit_select_exprs(&mut self.select.clone(), &mut |expr| {
            if let Expr::Column(path) = expr {
                // ORDER BY may name an output alias rather than a provider column.
                let Ok((slot, _, _)) = self.column(path) else {
                    return Ok(());
                };
                if slot % CATALOG_ROW_WIDTH == CLASS_RELOPTIONS
                    && self
                        .relations()
                        .nth(slot / CATALOG_ROW_WIDTH)
                        .is_some_and(|relation| {
                            relation.cte_id.is_none() && relation.name == "pg_class"
                        })
                {
                    option_columns.push(expr.clone());
                }
            }
            Ok::<_, ConnError>(())
        })?;
        if !option_columns.is_empty() {
            let identity = self
                .select
                .filter
                .as_ref()
                .and_then(|expr| self.reloptions_identity_filter(expr));
            for row in &rows {
                check_catalog_cancel(execution.cancel)?;
                if let Some(identity) = &identity {
                    if !matches!(self.evaluate(identity, row, execution)?, Value::Text(s) if s == "true")
                    {
                        continue;
                    }
                }
                for column in &option_columns {
                    self.evaluate(column, row, execution)?;
                }
            }
        }
        if self.select.limit == Some(0) {
            return Ok(Vec::new());
        }
        let database = execution.database.as_str();
        let snapshot = execution.snapshot.as_deref();
        let mut selected = Vec::new();
        for (row_index, row) in rows.into_iter().enumerate() {
            #[cfg(test)]
            maybe_pause_catalog_traversal_barrier(
                database,
                CatalogTraversalBarrierStage::FilterProjection,
                &self.select.from.name,
                row_index,
                execution.cancel,
            );
            check_catalog_cancel(execution.cancel)?;
            if let Some(filter) = &self.select.filter {
                if !matches!(self.evaluate(filter, &row, execution)?, Value::Text(s) if s == "true")
                {
                    continue;
                }
            }
            let keys = self
                .select
                .order
                .iter()
                .map(|order| {
                    self.evaluate(
                        self.order_expr(&order.expr)
                            .expect("validated order expression"),
                        &row,
                        execution,
                    )
                })
                .collect::<ConnResult<Vec<_>>>()?;
            selected.push((row, keys));
        }
        if self
            .select
            .projections
            .iter()
            .any(|p| has_aggregate(&p.expr))
        {
            let rows = selected.into_iter().map(|(row, _)| row).collect::<Vec<_>>();
            let mut result = Vec::new();
            for p in &self.select.projections {
                let mut expr = p.expr.clone();
                visit_expr(&mut expr, &mut |expr| {
                    if matches!(expr, Expr::CountRows) {
                        *expr = Expr::Integer(rows.len() as i64);
                    } else if let Expr::Call(path, args) = expr
                        && path.last().is_some_and(|name| name == "string_agg")
                    {
                        let mut text = None::<String>;
                        for row in &rows {
                            execution.comparison()?;
                            if let Value::Text(value) = self.evaluate(&args[0], row, execution)? {
                                if let Some(text) = &mut text {
                                    if let Value::Text(delimiter) =
                                        self.evaluate(&args[1], row, execution)?
                                    {
                                        append_catalog_aggregate(text, &delimiter)?;
                                    }
                                    append_catalog_aggregate(text, &value)?;
                                } else {
                                    let output = text.insert(String::new());
                                    append_catalog_aggregate(output, &value)?;
                                }
                            }
                        }
                        *expr = text.map_or(Expr::Null, Expr::Text);
                    } else if matches!(expr, Expr::ArrayAgg(_, _)) {
                        // Preserve the validated element identity through aggregate materialization.
                        let array_type = self
                            .expr_type(expr)
                            .map_err(|(_, message)| ConnError::Session(message))?
                            .0;
                        let Expr::ArrayAgg(value, order) = expr else {
                            unreachable!()
                        };
                        let mut values = Vec::new();
                        for row in &rows {
                            execution.comparison()?;
                            let keys = order
                                .iter()
                                .map(|o| self.evaluate(&o.expr, row, execution))
                                .collect::<ConnResult<Vec<_>>>()?;
                            values.push((self.evaluate(value, row, execution)?, keys));
                        }
                        values.sort_by(|(_, a), (_, b)| compare_keys(a, b, order));
                        let value = if values.is_empty() {
                            Value::Null
                        } else {
                            Value::Text(array_text(values.into_iter().map(|(v, _)| v)))
                        };
                        *expr = Expr::TypedLiteral(Box::new(literal(&value, 253)), array_type, 0);
                    }
                    Ok::<_, ConnError>(())
                })?;
                result.push(self.evaluate(&expr, &[], execution)?);
            }
            return Ok(if self.select.limit == Some(0) {
                Vec::new()
            } else {
                vec![result]
            });
        }
        if let Some(Expr::RowNumber {
            partition,
            order,
            descending,
        }) = self
            .select
            .projections
            .iter()
            .map(|projection| &projection.expr)
            .find(|expr| matches!(expr, Expr::RowNumber { .. }))
        {
            let partition = self.column(partition).expect("validated partition key").0;
            let order = self.column(order).expect("validated window order").0;
            let integer = |value: &Value| match value {
                Value::Signed(value) => Some(*value),
                Value::Null => None,
                _ => unreachable!("integer window key"),
            };
            let mut keys = Vec::with_capacity(selected.len());
            for (index, (row, _)) in selected.iter().enumerate() {
                execution.comparison()?;
                let order = integer(&row[order]);
                keys.push((index, integer(&row[partition]), (order.is_none(), order)));
            }
            execution.charge_work(keys.len() * (keys.len().max(1).ilog2() as usize + 1))?;
            keys.sort_by(|(_, a, x), (_, b, y)| {
                a.cmp(b)
                    .then_with(|| if *descending { y.cmp(x) } else { x.cmp(y) })
            });
            let mut previous = None;
            let mut ordinal = 0;
            for (index, partition, _) in keys {
                if previous != Some(partition) {
                    previous = Some(partition);
                    ordinal = 0;
                }
                ordinal += 1;
                selected[index].0.push(Value::Signed(ordinal));
            }
        }
        selected.sort_by(|(_, a), (_, b)| {
            for ((a, b), order) in a.iter().zip(b).zip(&self.select.order) {
                let comparison = match (a, b) {
                    (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
                    (Value::Null, _) => std::cmp::Ordering::Greater,
                    (_, Value::Null) => std::cmp::Ordering::Less,
                    (Value::Signed(a), Value::Signed(b)) => a.cmp(b),
                    (Value::Text(a), Value::Text(b)) => a.cmp(b),
                    _ => std::cmp::Ordering::Equal,
                };
                let comparison = if order.descending {
                    comparison.reverse()
                } else {
                    comparison
                };
                if !comparison.is_eq() {
                    return comparison;
                }
            }
            std::cmp::Ordering::Equal
        });
        check_catalog_cancel(execution.cancel)?;
        let mut projected = Vec::new();
        'projection: for (row, _) in selected {
            // PostgreSQL zips multiple projection SRFs, padding shorter arrays
            // with NULL. NULL/empty arrays emit no rows when all SRFs are empty.
            let mut arrays = Vec::new();
            let mut count = 1;
            for projection in &self.select.projections {
                if let Some((input, field)) = expand_index_key(&projection.expr) {
                    let mut values = numeric_array_values(&self.evaluate(input, &row, execution)?)?;
                    for (index, value) in values.iter_mut().enumerate() {
                        let ordinal = index as i64 + 1;
                        *value = match field {
                            Some("x") => continue,
                            Some("n") => Value::Signed(ordinal),
                            _ => match value {
                                Value::Signed(key) => Value::Text(format!("({key},{ordinal})")),
                                Value::Null => Value::Text(format!("(,{ordinal})")),
                                _ => unreachable!("validated int2vector"),
                            },
                        };
                    }
                    arrays.push(Some(values));
                    continue;
                }
                if let Expr::Call(path, args) = &projection.expr {
                    match path.last().map(String::as_str) {
                        Some("unnest") => {
                            let values =
                                numeric_array_values(&self.evaluate(&args[0], &row, execution)?)?;
                            arrays.push(Some(values));
                            continue;
                        }
                        Some("pg_partition_ancestors") => {
                            self.evaluate(
                                &Expr::Cast(Box::new(args[0].clone()), CastType::Regclass),
                                &row,
                                execution,
                            )?;
                            arrays.push(Some(Vec::new()));
                            continue;
                        }
                        _ => {}
                    }
                }
                arrays.push(None);
            }
            if arrays.iter().any(Option::is_some) {
                count = arrays.iter().flatten().map(Vec::len).max().unwrap_or(0);
            }
            for index in 0..count {
                execution.comparison()?;
                let output = self
                    .select
                    .projections
                    .iter()
                    .zip(&arrays)
                    .map(|(projection, array)| {
                        if let Some(values) = array {
                            Ok(values.get(index).unwrap_or(&Value::Null).clone())
                        } else if matches!(projection.expr, Expr::RowNumber { .. }) {
                            Ok(row.last().expect("window ordinal").clone())
                        } else {
                            self.evaluate(&projection.expr, &row, execution)
                        }
                    })
                    .collect::<ConnResult<Vec<_>>>()?;
                projected.push(output);
                if projected.len() > MAX_CATALOG_ROWS {
                    return Err(catalog_row_limit());
                }
                if !self.select.distinct && self.select.limit == Some(projected.len()) {
                    break 'projection;
                }
            }
        }
        if self.select.distinct {
            projected = distinct_rows(projected, execution)?;
        }
        projected.truncate(self.select.limit.unwrap_or(usize::MAX));
        projected
            .into_iter()
            .map(|row| {
                check_catalog_cancel(execution.cancel)?;
                row.into_iter()
                    .zip(&self.select.projections)
                    .map(|(value, projection)| {
                        if display
                            && self
                                .expr_type(&projection.expr)
                                .expect("validated expression")
                                .0
                                == crate::pg_oid::REGCLASS_TYPE
                        {
                            if let Value::Signed(oid) = value {
                                return Ok(Value::Text(crate::pg_oid::display_in_path(
                                    u32::try_from(oid).map_err(|_| {
                                        ConnError::Session("PG oid conversion out of range".into())
                                    })?,
                                    database,
                                    snapshot.ok_or_else(|| {
                                        ConnError::Session("schema snapshot is unavailable".into())
                                    })?,
                                    &self.relation_path,
                                    &execution
                                        .context
                                        .pg_namespace_facts()
                                        .transpose()?
                                        .unwrap_or_default(),
                                )?));
                            }
                        }
                        Ok(value)
                    })
                    .collect()
            })
            .collect()
    }
}

fn catalog_conjuncts<'a>(expr: &'a Expr, terms: &mut Vec<&'a Expr>) {
    if let Expr::And(left, right) = expr {
        catalog_conjuncts(left, terms);
        catalog_conjuncts(right, terms);
    } else {
        terms.push(expr);
    }
}

fn catalog_equality_inputs(
    expr: &Expr,
    aliases: &std::collections::HashMap<&str, u16>,
) -> Option<u16> {
    match expr {
        Expr::Column(path) if path.len() == 2 => aliases.get(path[0].as_str()).copied(),
        Expr::Subscript(array, index) => Some(
            catalog_equality_inputs(array, aliases)? | catalog_equality_inputs(index, aliases)?,
        ),
        Expr::Text(_) | Expr::Integer(_) | Expr::Parameter(_) => Some(0),
        _ => None,
    }
}

fn and_catalog_term(conjunction: &mut Option<Expr>, term: Expr) {
    *conjunction = Some(match conjunction.take() {
        Some(previous) => Expr::And(Box::new(previous), Box::new(term)),
        None => term,
    });
}

fn constant_series(expr: &Expr) -> bool {
    matches!(expr, Expr::Call(_, args)
        if matches!(args.as_slice(), [Expr::Integer(start), Expr::Integer(end)]
            if i32::try_from(*start).is_ok() && i32::try_from(*end).is_ok()))
}

fn expand_index_key(expr: &Expr) -> Option<(&Expr, Option<&str>)> {
    let (call, field) = match expr {
        Expr::RecordField(call, field) => (call.as_ref(), Some(field.as_str())),
        _ => (expr, None),
    };
    match call {
        Expr::Call(path, args)
            if matches!(path.as_slice(), [schema, name]
            if schema == "information_schema" && name == "_pg_expandarray") =>
        {
            let [input] = args.as_slice() else {
                return None;
            };
            Some((input, field))
        }
        _ => None,
    }
}

fn reject_nested_catalog_srf(expr: &Expr) -> ParseResult<()> {
    visit_expr(&mut expr.clone(), &mut |expr| {
        if matches!(expr, Expr::Call(path, _) if matches!(path.last().map(String::as_str), Some("unnest" | "pg_partition_ancestors" | "generate_series" | "_pg_expandarray")))
        {
            return Err((
                "0A000",
                "catalog set-returning function requires a supported projection or source".into(),
            ));
        }
        Ok(())
    })
}

fn distinct_rows(rows: Vec<Vec<Value>>, execution: &Execution<'_>) -> ConnResult<Vec<Vec<Value>>> {
    let mut result = Vec::new();
    for row in rows {
        let mut duplicate = false;
        for previous in &result {
            execution.comparison()?;
            if previous == &row {
                duplicate = true;
                break;
            }
        }
        if !duplicate {
            result.push(row);
        }
    }
    Ok(result)
}

fn catalog_like(value: &str, pattern: &str) -> ConnResult<bool> {
    use astersql_expression::collate::{WildcardPattern, derivedBinPattern};

    if pattern.len() > 1024 {
        return Err(database_identity_unavailable(
            "catalog LIKE pattern is too long",
        ));
    }
    let mut compiled = derivedBinPattern::default();
    if pattern.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0 {
        compiled.Compile(pattern, b'\\');
        return Ok(compiled.DoMatch(value));
    }
    // PG reports an incomplete escape only when matching reaches it. In a
    // terminal wildcard run a percent can inspect the escape even when its
    // following underscores consumed the final character.
    let prefix = &pattern[..pattern.len() - 1];
    let mut wildcards = "";
    let mut escaped = false;
    for (offset, ch) in prefix.char_indices() {
        if escaped || !matches!(ch, '%' | '_') {
            escaped = !escaped && ch == '\\';
            wildcards = "";
        } else if wildcards.is_empty() {
            wildcards = &prefix[offset..];
        }
    }
    let mut reachable = prefix.to_owned();
    if let Some(first_percent) = wildcards.find('%') {
        reachable.truncate(prefix.len() - wildcards.len());
        let underscores = wildcards.bytes().filter(|&b| b == b'_').count();
        reachable.extend(std::iter::repeat_n('_', underscores.max(first_percent + 1)));
    } else {
        reachable.push('_');
    }
    reachable.push('%');
    compiled.Compile(&reachable, b'\\');
    if !compiled.DoMatch(value) {
        return Ok(false);
    }
    Err(ConnError::PgFunction(
        astersql_session::runtime::PgFunctionError {
            detail: None,
            state: "22025",
            message: "LIKE pattern must not end with escape character".into(),
            hint: None,
            position: None,
        },
    ))
}

fn catalog_text_array(code: u8) -> bool {
    use crate::pg_result::CatalogColumnType::{AclArray, NameArray, TextArray, VarcharArray};
    code == AclArray as u8
        || code == NameArray as u8
        || code == TextArray as u8
        || code == VarcharArray as u8
}

fn textual_type(code: u8) -> bool {
    if code == crate::pg_result::CatalogColumnType::Varchar as u8
        || code == crate::pg_result::CatalogColumnType::YesOrNo as u8
    {
        return true;
    }
    code == astersql_parser_mysql::r#type::TypePgName
        || code == crate::pg_result::CatalogColumnType::Name as u8
        || code == 253
        || code == crate::pg_result::CatalogColumnType::InternalChar as u8
        || code == crate::pg_result::CatalogColumnType::Char as u8
}
fn literal(value: &Value, code: u8) -> Expr {
    match value {
        Value::Null => Expr::Null,
        Value::Signed(n) => Expr::Integer(*n),
        Value::Text(s) if code == 1 => Expr::Boolean(s == "true" || s == "t"),
        Value::Text(s) => Expr::Text(s.clone()),
        _ => unreachable!("catalog scalar value"),
    }
}
fn append_catalog_aggregate(output: &mut String, value: &str) -> ConnResult<()> {
    if value.len() > MAX_CATALOG_AGGREGATE_BYTES - output.len() {
        return Err(catalog_row_limit());
    }
    output.push_str(value);
    Ok(())
}

fn has_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::ArrayAgg(_, _) | Expr::CountRows => true,
        Expr::Cast(e, _)
        | Expr::RecordField(e, _)
        | Expr::TypedLiteral(e, _, _)
        | Expr::ArrayUnnest { input: e, .. } => has_aggregate(e),
        Expr::Subscript(a, b) | Expr::Arithmetic(a, _, b) => has_aggregate(a) || has_aggregate(b),
        Expr::Call(path, args) => {
            path.last().is_some_and(|name| name == "string_agg") || args.iter().any(has_aggregate)
        }
        Expr::Case { condition, yes, no } => {
            has_aggregate(condition) || has_aggregate(yes) || has_aggregate(no)
        }
        Expr::Not(inner)
        | Expr::IsNull(inner)
        | Expr::NotNull(inner)
        | Expr::InSubquery(inner, _) => has_aggregate(inner),
        Expr::In(inner, values) => has_aggregate(inner) || values.iter().any(has_aggregate),
        Expr::Equal(left, right)
        | Expr::Regex(left, right)
        | Expr::Like(left, right)
        | Expr::Compare(left, _, right)
        | Expr::And(left, right)
        | Expr::Or(left, right)
        | Expr::Any(left, right) => has_aggregate(left) || has_aggregate(right),
        _ => false,
    }
}
fn ungrouped_column(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) => true,
        Expr::ArrayAgg(_, _) | Expr::ScalarSubquery(_) => false,
        Expr::ArrayUnnest { input, .. } | Expr::RecordField(input, _) => ungrouped_column(input),
        Expr::Cast(e, _) | Expr::TypedLiteral(e, _, _) => ungrouped_column(e),
        Expr::Subscript(a, b) | Expr::Arithmetic(a, _, b) => {
            ungrouped_column(a) || ungrouped_column(b)
        }
        Expr::Call(path, args) => {
            !path.last().is_some_and(|name| name == "string_agg")
                && args.iter().any(ungrouped_column)
        }
        Expr::Case { condition, yes, no } => {
            ungrouped_column(condition) || ungrouped_column(yes) || ungrouped_column(no)
        }
        Expr::Not(inner)
        | Expr::IsNull(inner)
        | Expr::NotNull(inner)
        | Expr::InSubquery(inner, _) => ungrouped_column(inner),
        Expr::In(inner, values) => ungrouped_column(inner) || values.iter().any(ungrouped_column),
        Expr::Equal(left, right)
        | Expr::Regex(left, right)
        | Expr::Like(left, right)
        | Expr::Compare(left, _, right)
        | Expr::And(left, right)
        | Expr::Or(left, right)
        | Expr::Any(left, right) => ungrouped_column(left) || ungrouped_column(right),
        _ => false,
    }
}
fn compare_keys(
    a: &[Value],
    b: &[Value],
    order: &[pg_catalog_query::Ordering],
) -> std::cmp::Ordering {
    for ((a, b), key) in a.iter().zip(b).zip(order) {
        let cmp = match (a, b) {
            (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
            (Value::Null, _) => std::cmp::Ordering::Greater,
            (_, Value::Null) => std::cmp::Ordering::Less,
            (Value::Signed(a), Value::Signed(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            _ => std::cmp::Ordering::Equal,
        };
        let cmp = if key.descending { cmp.reverse() } else { cmp };
        if !cmp.is_eq() {
            return cmp;
        }
    }
    std::cmp::Ordering::Equal
}
fn numeric_array_element(code: u8) -> Option<u8> {
    use crate::pg_result::CatalogColumnType as T;
    if code == T::Int2Array as u8 || code == T::Int2Vector as u8 {
        Some(2)
    } else if code == T::Int4Array as u8 {
        Some(3)
    } else if code == T::Int8Array as u8 {
        Some(8)
    } else if code == T::OidArray as u8 || code == T::OidVector as u8 {
        Some(crate::pg_oid::OID_TYPE)
    } else {
        None
    }
}
// Providers produce one-dimensional numeric arrays/vectors, never arbitrary PG text arrays.
fn numeric_array_values(value: &Value) -> ConnResult<Vec<Value>> {
    let Value::Text(text) = value else {
        return if *value == Value::Null {
            Ok(Vec::new())
        } else {
            Err(ConnError::UnsupportedCommand(0))
        };
    };
    let mut values = Vec::new();
    let array = text.starts_with('{') && text.ends_with('}');
    let text = if array {
        &text[1..text.len() - 1]
    } else {
        text.as_str()
    };
    for item in text
        .split(|c: char| {
            if array {
                c == ','
            } else {
                c.is_ascii_whitespace()
            }
        })
        .filter(|s| !s.is_empty())
    {
        if values.len() >= MAX_CATALOG_ROWS {
            return Err(catalog_row_limit());
        }
        values.push(if item.trim() == "NULL" {
            Value::Null
        } else {
            Value::Signed(
                item.trim()
                    .parse()
                    .map_err(|_| ConnError::Session("invalid numeric catalog array".into()))?,
            )
        });
    }
    Ok(values)
}
fn unnest_projection(projection: &Expr, element: &Expr) -> ParseResult<Expr> {
    // The bounded ARRAY subquery admits scalar casts of its single unnest column.
    // This keeps the local name out of outer catalog binding and correlation.
    match projection {
        Expr::Column(path) if matches!(path.as_slice(), [name] if name == "unnest") => {
            Ok(element.clone())
        }
        Expr::Cast(inner, target) => Ok(Expr::Cast(
            Box::new(unnest_projection(inner, element)?),
            *target,
        )),
        _ => Err(("0A000", "unsupported catalog unnest projection".into())),
    }
}
fn array_text(values: impl Iterator<Item = Value>) -> String {
    let values = values
        .map(|v| match v {
            Value::Null => "NULL".into(),
            Value::Signed(n) => n.to_string(),
            Value::Text(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
            _ => unreachable!("catalog array element"),
        })
        .collect::<Vec<_>>();
    format!("{{{}}}", values.join(","))
}
fn numeric_type(code: u8) -> bool {
    matches!(
        code,
        2 | 3 | 8 | crate::pg_oid::OID_TYPE | crate::pg_oid::REGCLASS_TYPE
    )
}
fn catalog_parameter_type(oid: u32) -> ParseResult<(u8, usize)> {
    Ok(match oid {
        0 => return Err(("42P18", "could not determine catalog parameter type".into())),
        26 => (crate::pg_oid::OID_TYPE, 0),
        28 => (crate::pg_result::CatalogColumnType::Xid as u8, 0),
        19 => (crate::pg_result::CatalogColumnType::Name as u8, 0),
        194 => (crate::pg_result::CatalogColumnType::PgNodeTree as u8, 0),
        16 => (1, astersql_parser_mysql::r#type::IsBooleanFlag),
        20 => (8, 0),
        21 => (2, 0),
        23 => (3, 0),
        25 | 1042 | 1043 => (253, 0),
        _ => return Err(("0A000", "unsupported catalog parameter OID".into())),
    })
}

fn visit_all_select_exprs<E>(
    select: &mut Select,
    visitor: &mut impl FnMut(&mut Expr) -> Result<(), E>,
) -> Result<(), E> {
    for cte in &mut select.ctes {
        visit_all_select_exprs(&mut cte.query, visitor)?;
    }
    for (_, arm) in &mut select.unions {
        visit_all_select_exprs(arm, visitor)?;
    }
    visit_select_exprs(select, &mut |expr| {
        if let Expr::InSubquery(_, query)
        | Expr::ScalarSubquery(query)
        | Expr::ArraySubquery(query) = expr
        {
            visit_all_select_exprs(query, visitor)?;
        }
        visitor(expr)
    })
}

fn visit_select_exprs<E>(
    select: &mut Select,
    visitor: &mut impl FnMut(&mut Expr) -> Result<(), E>,
) -> Result<(), E> {
    for p in &mut select.projections {
        visit_expr(&mut p.expr, visitor)?;
    }
    if let Some(function) = &mut select.from.function {
        visit_expr(&mut function.expr, visitor)?;
    }
    for j in &mut select.joins {
        if let Some(function) = &mut j.relation.function {
            visit_expr(&mut function.expr, visitor)?;
        }
        visit_expr(&mut j.on, visitor)?;
    }
    if let Some(f) = &mut select.filter {
        visit_expr(f, visitor)?;
    }
    for o in &mut select.order {
        visit_expr(&mut o.expr, visitor)?;
    }
    Ok(())
}
fn visit_expr<E>(
    expr: &mut Expr,
    visitor: &mut impl FnMut(&mut Expr) -> Result<(), E>,
) -> Result<(), E> {
    match expr {
        Expr::TypedLiteral(e, _, _)
        | Expr::Cast(e, _)
        | Expr::RecordField(e, _)
        | Expr::Not(e)
        | Expr::IsNull(e)
        | Expr::NotNull(e)
        | Expr::InSubquery(e, _) => visit_expr(e, visitor)?,
        Expr::ArrayAgg(e, order) => {
            visit_expr(e, visitor)?;
            for key in order {
                visit_expr(&mut key.expr, visitor)?;
            }
        }
        Expr::Call(_, values) => {
            for v in values {
                visit_expr(v, visitor)?;
            }
        }
        Expr::In(e, values) => {
            visit_expr(e, visitor)?;
            for v in values {
                visit_expr(v, visitor)?;
            }
        }
        Expr::ArrayUnnest {
            input,
            projection: _,
        } => visit_expr(input, visitor)?,
        Expr::Subscript(a, b)
        | Expr::Arithmetic(a, _, b)
        | Expr::Any(a, b)
        | Expr::Equal(a, b)
        | Expr::Regex(a, b)
        | Expr::Like(a, b)
        | Expr::Compare(a, _, b)
        | Expr::And(a, b)
        | Expr::Or(a, b) => {
            visit_expr(a, visitor)?;
            visit_expr(b, visitor)?;
        }
        Expr::Case { condition, yes, no } => {
            visit_expr(condition, visitor)?;
            visit_expr(yes, visitor)?;
            visit_expr(no, visitor)?;
        }
        _ => {}
    }
    visitor(expr)
}

// Description fields are NULL-extended for an unmatched LEFT JOIN.
fn description_column(relation: &str, name: &str) -> Option<(usize, u8, usize)> {
    match (relation, name) {
        ("pg_description" | "pg_shdescription", "description") => Some((2, 253, 0)),
        ("pg_description" | "pg_shdescription", "objoid") => {
            Some((6, crate::pg_result::CatalogColumnType::Oid as u8, 0))
        }
        ("pg_description" | "pg_shdescription", "classoid") => {
            Some((7, crate::pg_result::CatalogColumnType::Oid as u8, 0))
        }
        ("pg_description", "objsubid") => Some((9, 3, 0)),
        _ => None,
    }
}

/// PG-only checked namespace mapping shared with all later directory providers.
pub(crate) fn namespace_oid(id: i64) -> ConnResult<i64> {
    crate::pg_oid::namespace_oid(id).map(i64::from)
}

// The registered source fields of the schema/table reflection projections.
struct SystemCatalogAttribute {
    relation: &'static str,
    slot: usize,
    attribute: i16,
    name: &'static str,
    type_oid: u32,
}
const SYSTEM_CATALOG_ATTRIBUTES: &[SystemCatalogAttribute] = &[
    SystemCatalogAttribute {
        relation: "pg_class",
        slot: CLASS_RELOPTIONS,
        attribute: 33,
        name: "reloptions",
        type_oid: 1009,
    },
    SystemCatalogAttribute {
        relation: "pg_class",
        slot: CLASS_RELTUPLES,
        attribute: 11,
        name: "reltuples",
        type_oid: 700,
    },
    SystemCatalogAttribute {
        relation: "pg_class",
        slot: CLASS_RELPAGES,
        attribute: 10,
        name: "relpages",
        type_oid: 23,
    },
    SystemCatalogAttribute {
        relation: "pg_indexes",
        slot: 0,
        attribute: 1,
        name: "schemaname",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_indexes",
        slot: 1,
        attribute: 2,
        name: "tablename",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_indexes",
        slot: 2,
        attribute: 3,
        name: "indexname",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_indexes",
        slot: 3,
        attribute: 4,
        name: "tablespace",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_indexes",
        slot: 4,
        attribute: 5,
        name: "indexdef",
        type_oid: 25,
    },
    SystemCatalogAttribute {
        relation: "pg_settings",
        slot: 0,
        attribute: 1,
        name: "name",
        type_oid: 25,
    },
    SystemCatalogAttribute {
        relation: "pg_settings",
        slot: 1,
        attribute: 2,
        name: "setting",
        type_oid: 25,
    },
    SystemCatalogAttribute {
        relation: "pg_attribute",
        slot: 2,
        attribute: 2,
        name: "attname",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_constraint",
        slot: 1,
        attribute: 2,
        name: "conname",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_namespace",
        slot: 1,
        attribute: 2,
        name: "nspname",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_class",
        slot: 1,
        attribute: 2,
        name: "relname",
        type_oid: 19,
    },
    SystemCatalogAttribute {
        relation: "pg_description",
        slot: 2,
        attribute: 4,
        name: "description",
        type_oid: 25,
    },
];

fn namespace_row(oid: i64, name: &str) -> Vec<Value> {
    vec![
        Value::Signed(oid),
        Value::Text(name.into()),
        Value::Null,
        Value::Text("false".into()),
        Value::Text("true".into()),
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
    ]
}

const HEAP_ACCESS_METHOD: i64 = 2;
const BTREE_ACCESS_METHOD: i64 = 403;

fn class_row(oid: u32, name: &str, namespace: u32, kind: &str) -> Vec<Value> {
    vec![
        Value::Signed(i64::from(oid)),
        Value::Text(name.into()),
        Value::Signed(i64::from(namespace)),
        Value::Text(kind.into()),
        Value::Null,
        Value::Signed(0),
        Value::Null,
        Value::Text("p".into()),
        Value::Text("false".into()),
        Value::Null,
        Value::Signed(0),
        Value::Null,
        Value::Null,
        Value::Null, // relation ACL is supplied by the shared model provider
        // Native storage has no PG tablespace and explicit PG declarations are refused.
        // Zero means no explicit assignment, not a fabricated default object identity.
        Value::Signed(0),
        // Views and sequences have no explicit relation access method.
        if matches!(kind, "v" | "S") {
            Value::Signed(0)
        } else {
            Value::Null
        },
    ]
}

// One execution snapshot supplies identities and full model metadata. Native
// auto-increment columns are not sequences; only actual Sequence objects are S.
pub(crate) fn class_rows(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
) -> ConnResult<Vec<Vec<Value>>> {
    class_rows_with_cancel(snapshot, database, &CancellationToken::new())
}

fn class_rows_with_cancel(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
) -> ConnResult<Vec<Vec<Value>>> {
    check_catalog_cancel(cancel)?;
    let mut rows: Vec<_> = crate::pg_oid::SYSTEM_RELATIONS
        .iter()
        .map(|(name, oid)| {
            if matches!(*name, "pg_settings" | "pg_indexes") {
                return class_row(*oid, name, 11, "v");
            }
            let mut row = class_row(*oid, name, 11, "r");
            // These registered catalog tables use the supported logical heap method.
            row[15] = Value::Signed(HEAP_ACCESS_METHOD);
            row
        })
        .collect();
    let Some(schema) = snapshot
        .AllSchemas()
        .into_iter()
        .find(|s| s.name.lower == database.to_lowercase())
    else {
        return Ok(rows);
    };
    // Invalid native identity is a metadata capability gate; literal OID casts
    // retain their separate 22003 numeric-overflow contract.
    let namespace =
        crate::pg_oid::namespace_oid(schema.id).map_err(|_| ConnError::UnsupportedCommand(0))?;
    let mut user_tables_seen = 0usize;
    for table in snapshot
        .SchemaTableInfos(&schema.name)
        .map_err(|e| ConnError::Session(e.to_string()))?
    {
        let model = table
            .model_meta
            .as_ref()
            .ok_or(ConnError::UnsupportedCommand(0))?;
        if model.State != astersql_meta_model::StatePublic {
            continue;
        }
        #[cfg(test)]
        maybe_pause_catalog_traversal_barrier(
            database,
            CatalogTraversalBarrierStage::ProviderScan,
            "pg_class",
            user_tables_seen,
            cancel,
        );
        check_catalog_cancel(cancel)?;
        user_tables_seen += 1;
        let namespace = model
            .PostgreSQLNamespace
            .as_ref()
            .map_or(Ok(namespace), |(id, _)| crate::pg_oid::namespace_oid(*id))
            .map_err(|_| ConnError::UnsupportedCommand(0))?;
        let partitioned = model.GetPartitionInfo().is_some();
        let kind = if model.View.is_some() {
            "v"
        } else if model.Sequence.is_some() {
            "S"
        } else if partitioned {
            "?"
        } else {
            "r"
        };
        let mut relation = class_row(
            crate::pg_oid::table_oid(model.ID).map_err(|_| ConnError::UnsupportedCommand(0))?,
            model
                .PostgreSQLNamespace
                .as_ref()
                .map_or(model.Name.O.as_str(), |(_, name)| name.as_str()),
            namespace,
            kind,
        );
        relation[4] = catalog_row_xmin(model, "r");
        relation[11] = model.PostgreSQLOwner.map_or(Value::Null, Value::Signed);
        let indexes = catalog_indexes(model)?;
        if kind == "r" && model.PostgreSQLNumericText {
            // PG CREATE TABLE sets its storage-declaration flags even for
            // public tables whose logical namespace uses the native default.
            relation[15] = Value::Signed(HEAP_ACCESS_METHOD);
            relation.extend([
                Value::Signed(model.PostgreSQLChecks.len() as i64),
                Value::Text(
                    indexes
                        .iter()
                        .any(|index| index.State == astersql_meta_model::StatePublic)
                        .to_string(),
                ),
                Value::Text("false".into()), // no user rewrite-rule DDL
                // FK trigger rows have no PG identity yet.
                if model.ForeignKeys.is_empty() {
                    Value::Text("false".into())
                } else {
                    Value::Null
                },
                Value::Text("false".into()), // no RLS DDL
                Value::Text("false".into()),
                Value::Signed(0),        // no independent TOAST relation
                Value::Signed(0),        // no typed-table DDL
                Value::Text("d".into()), // no ALTER REPLICA IDENTITY
            ]);
        }
        if kind == "r" && model.TempTableType == astersql_meta_model::TempTableNone {
            if let Some(options) = &model.PostgreSQLStorageOptions {
                relation.resize(CLASS_RELOPTIONS_KNOWN + 1, Value::Null);
                relation[CLASS_RELOPTIONS_KNOWN] = Value::Signed(1);
                // A known empty declaration is SQL NULL, not an empty array.
                if !options.is_empty() {
                    relation[CLASS_RELOPTIONS] =
                        Value::Text(array_text(options.iter().cloned().map(Value::Text)));
                }
            }
        }
        rows.push(relation);
        for index in &indexes {
            check_catalog_cancel(cancel)?;
            if index.State == astersql_meta_model::StatePublic {
                let mut relation = class_row(
                    crate::pg_oid::index_oid(model.ID, index.ID)
                        .map_err(|_| ConnError::UnsupportedCommand(0))?,
                    &index.Name.O,
                    namespace,
                    if partitioned { "?" } else { "i" },
                );
                relation[4] = catalog_row_xmin(model, &format!("i:{}", index.ID));
                relation[11] = model.PostgreSQLOwner.map_or(Value::Null, Value::Signed);
                if !partitioned && index.PostgreSQLBuildComplete && is_ordinary_catalog_index(index)
                {
                    relation[15] = Value::Signed(BTREE_ACCESS_METHOD);
                    if index.ID > 0 {
                        relation.resize(CLASS_INDEX_ID + 1, Value::Null);
                        relation[CLASS_INDEX_TABLE_ID] = Value::Signed(model.ID);
                        relation[CLASS_INDEX_ID] = Value::Signed(index.ID);
                    }
                }
                rows.push(relation);
            }
        }
    }
    Ok(rows)
}

/// Project only live object identities, with the actual description class.
fn catalog_object_comments(
    context: &dyn TiDBContext,
    database: &str,
    shared: bool,
) -> ConnResult<Vec<Vec<Value>>> {
    let facts = context
        .pg_namespace_facts()
        .transpose()?
        .unwrap_or_default();
    let Some(standard) = facts.iter().find_map(|f| f.standard.as_ref()) else {
        return Ok(Vec::new());
    };
    let snapshot = context
        .schema_snapshot()
        .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?;
    let mut rows = Vec::new();
    let mut push = |oid, class, text: &str| {
        let mut row = vec![Value::Null; 10];
        row[2] = Value::Text(text.into());
        row[6] = Value::Signed(oid);
        row[7] = Value::Signed(class);
        row[9] = Value::Signed(0);
        rows.push(row);
    };
    if shared {
        for db in snapshot.AllSchemas() {
            if let Some(comment) = standard.database_comments.get(&db.id) {
                push(namespace_oid(db.id)?, 1262, comment);
            }
        }
    } else if let Some(db) = snapshot.SchemaByName(&astersql_infoschema::CiString::new(database)) {
        if let Some(comments) = standard.namespace_comments.get(&db.id) {
            for ns in &facts {
                if let Some(comment) = comments.get(&ns.id) {
                    push(
                        if ns.name == "pg_catalog" {
                            11
                        } else {
                            namespace_oid(ns.id)?
                        },
                        2615,
                        comment,
                    );
                }
            }
        }
    }
    Ok(rows)
}

// Both native providers read the execution snapshot and share pg_class identities.
fn native_metadata_rows(
    name: &str,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
) -> ConnResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for table in snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .map_err(|e| ConnError::Session(e.to_string()))?
    {
        check_catalog_cancel(cancel)?;
        let model = table
            .model_meta
            .as_ref()
            .ok_or(ConnError::UnsupportedCommand(0))?;
        if model.State != astersql_meta_model::StatePublic {
            continue;
        }
        let oid = i64::from(crate::pg_oid::table_oid(model.ID)?);
        if name == "pg_sequence" {
            if let Some(sequence) = &model.Sequence {
                rows.push(vec![
                    Value::Signed(oid),
                    Value::Signed(i64::from(sequence_declared_type(
                        snapshot, database, model,
                    )?)),
                    Value::Signed(sequence.Start),
                    Value::Signed(sequence.Increment),
                    Value::Signed(sequence.MinValue),
                    Value::Signed(sequence.MaxValue),
                    Value::Signed(if sequence.Cache {
                        sequence.CacheValue
                    } else {
                        1
                    }),
                    Value::Text(sequence.Cycle.to_string()),
                ]);
            }
        } else {
            let mut comment = |object: i64, subid: i64, text: &str| {
                if !text.is_empty() {
                    let mut row = vec![Value::Null; 10];
                    row[2] = Value::Text(text.into());
                    row[6] = Value::Signed(object);
                    row[7] = Value::Signed(1259);
                    row[9] = Value::Signed(subid);
                    rows.push(row);
                }
            };
            comment(
                oid,
                0,
                model
                    .Sequence
                    .as_ref()
                    .map_or(model.Comment.as_str(), |s| s.Comment.as_str()),
            );
            for column in &model.Columns {
                if column.State == astersql_meta_model::StatePublic && !column.Hidden {
                    comment(
                        oid,
                        i64::from(
                            model
                                .postgresql_attribute_number(column.ID)
                                .map_err(|_| ConnError::UnsupportedCommand(0))?,
                        ),
                        &column.Comment,
                    );
                }
            }
            for index in &model.Indices {
                if index.State == astersql_meta_model::StatePublic {
                    comment(
                        i64::from(crate::pg_oid::index_oid(model.ID, index.ID)?),
                        0,
                        &index.Comment,
                    );
                }
            }
        }
        if rows.len() > MAX_CATALOG_ROWS {
            return Err(catalog_row_limit());
        }
    }
    Ok(rows)
}

// Project only the representable native sequence dependency: its persistent
// schema membership. SequenceInfo has no owning table/column, and the native
// default builder does not retain resolved sequence IDs. Neither AUTO_INCREMENT
// nor default SQL text justifies a PostgreSQL auto/internal ownership edge.
// This is a bounded sequence provider, not a general PostgreSQL dependency graph.
fn sequence_dependency_rows(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
) -> ConnResult<Vec<Vec<Value>>> {
    check_catalog_cancel(cancel)?;
    let Some(schema) = snapshot
        .AllSchemas()
        .into_iter()
        .find(|s| s.name.lower == database.to_lowercase())
    else {
        return Ok(Vec::new());
    };
    let namespace = i64::from(crate::pg_oid::namespace_oid(schema.id)?);
    // Use the same fixed identities as regclass resolution and pg_class.
    let catalog_oid = |name| {
        crate::pg_oid::SYSTEM_RELATIONS
            .iter()
            .find(|(relation, _)| *relation == name)
            .map(|(_, oid)| i64::from(*oid))
            .expect("sequence dependency catalog must be registered")
    };
    let classid = catalog_oid("pg_class");
    let refclassid = catalog_oid("pg_namespace");
    let mut rows = Vec::new();
    for table in snapshot
        .SchemaTableInfos(&schema.name)
        .map_err(|e| ConnError::Session(e.to_string()))?
    {
        check_catalog_cancel(cancel)?;
        let model = table.model_meta.as_ref().ok_or_else(|| {
            ConnError::Session(format!(
                "complete table metadata is unavailable for {}",
                table.name.original
            ))
        })?;
        if model.State == astersql_meta_model::StatePublic {
            for column in &model.Columns {
                if let Some(identity) = &column.PostgreSQLIdentity {
                    rows.push(vec![
                        Value::Signed(classid),
                        Value::Signed(i64::from(crate::pg_oid::table_oid(identity.SequenceID)?)),
                        Value::Signed(classid),
                        Value::Signed(i64::from(crate::pg_oid::table_oid(model.ID)?)),
                        Value::Signed(i64::from(
                            model
                                .postgresql_attribute_number(column.ID)
                                .map_err(|_| ConnError::UnsupportedCommand(0))?,
                        )),
                        Value::Text("i".into()),
                        Value::Signed(0),
                    ]);
                    if rows.len() > MAX_CATALOG_ROWS {
                        return Err(catalog_row_limit());
                    }
                }
            }
        }
        if model.State != astersql_meta_model::StatePublic || model.Sequence.is_none() {
            continue;
        }
        if let Some((id, column)) = model.PostgreSQLSequenceOwner {
            let target = snapshot
                .TableByID(id)
                .and_then(|t| t.ModelMeta().ok())
                .filter(|t| t.DBID == model.DBID && t.State == astersql_meta_model::StatePublic)
                .ok_or(ConnError::UnsupportedCommand(0))?;
            let attnum = target
                .postgresql_attribute_number(column)
                .map_err(|_| ConnError::UnsupportedCommand(0))?;
            if !target
                .Columns
                .iter()
                .any(|c| c.ID == column && c.State == astersql_meta_model::StatePublic && !c.Hidden)
            {
                return Err(ConnError::UnsupportedCommand(0));
            }
            rows.push(vec![
                Value::Signed(classid),
                Value::Signed(i64::from(crate::pg_oid::table_oid(model.ID)?)),
                Value::Signed(classid),
                Value::Signed(i64::from(crate::pg_oid::table_oid(id)?)),
                Value::Signed(i64::from(attnum)),
                Value::Text("a".into()),
                Value::Signed(0),
            ]);
        }
        let namespace = model
            .PostgreSQLNamespace
            .as_ref()
            .map_or(Ok(namespace), |(id, _)| {
                crate::pg_oid::namespace_oid(*id).map(i64::from)
            })?;
        rows.push(vec![
            Value::Signed(classid),
            Value::Signed(i64::from(crate::pg_oid::table_oid(model.ID)?)),
            Value::Signed(refclassid),
            Value::Signed(namespace),
            Value::Signed(0),
            Value::Text("n".into()),
            Value::Signed(0),
        ]);
        if rows.len() > MAX_CATALOG_ROWS {
            return Err(catalog_row_limit());
        }
    }
    Ok(rows)
}

// This bounded registry describes only the PG adapter's introspection
// primitives, not the shared expression engine or PostgreSQL's full pg_proc.
// Native INFORMATION_SCHEMA.ROUTINES/PARAMETERS are empty because stored
// programs are unsupported (session/runtime/system_query.rs). No user routine
// is invented in public. Synthetic OIDs stay below pg_oid's native range.
const INTERNAL_LANGUAGE_OID: i64 = 12;
const SQL_LANGUAGE_OID: i64 = 14;
struct IntrospectionFunction {
    oid: i64,
    name: &'static str,
    namespace: i64,
    input_types: &'static [i64],
    result_type: i64,
    arguments: &'static str,
    result: &'static str,
}
const FUNCTION_INTROSPECTION: &[IntrospectionFunction] = &[
    IntrospectionFunction {
        oid: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[0].0,
        name: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[0].1,
        namespace: 11,
        input_types: &[26],
        result_type: 25,
        arguments: "oid",
        result: "text",
    },
    IntrospectionFunction {
        oid: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[1].0,
        name: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[1].1,
        namespace: 11,
        input_types: &[26],
        result_type: 25,
        arguments: "oid",
        result: "text",
    },
    IntrospectionFunction {
        oid: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[2].0,
        name: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[2].1,
        namespace: 11,
        input_types: &[26],
        result_type: 25,
        arguments: "oid",
        result: "text",
    },
    IntrospectionFunction {
        oid: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[3].0,
        name: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[3].1,
        namespace: 11,
        input_types: &[26],
        result_type: 25,
        arguments: "oid",
        result: "text",
    },
    IntrospectionFunction {
        oid: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[4].0,
        name: astersql_session::runtime::PG_INTROSPECTION_FUNCTION_IDENTITIES[4].1,
        namespace: 11,
        input_types: &[26, 23],
        result_type: 25,
        arguments: "oid, integer",
        result: "text",
    },
];
// Input function identities for the catalog's registered PostgreSQL types.
// The OIDs and signatures are from PG18 pg_type.dat and pg_proc.dat. These
// declarations describe the wire codecs and do not register SQL callables.
const DOMAIN_INPUT: i64 = 2597;
struct TypeInputFunction {
    oid: i64,
    name: &'static str,
    result: i64,
    args: &'static str,
    volatility: &'static str,
}
impl TypeInputFunction {
    const fn new(
        oid: i64,
        name: &'static str,
        result: i64,
        args: &'static str,
        volatility: &'static str,
    ) -> Self {
        Self {
            oid,
            name,
            result,
            args,
            volatility,
        }
    }
}
const INPUT_STRING: &str = "2275";
const INPUT_WITH_TYPMOD: &str = "2275 26 23";
const TYPE_INPUT_FUNCTIONS: &[TypeInputFunction] = &[
    TypeInputFunction::new(1031, "aclitemin", 1033, INPUT_STRING, "s"),
    TypeInputFunction::new(750, "array_in", 2277, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(1242, "boolin", 16, INPUT_STRING, "i"),
    TypeInputFunction::new(1044, "bpcharin", 1042, INPUT_WITH_TYPMOD, "i"),
    TypeInputFunction::new(1244, "byteain", 17, INPUT_STRING, "i"),
    TypeInputFunction::new(1245, "charin", 18, INPUT_STRING, "i"),
    TypeInputFunction::new(1084, "date_in", 1082, INPUT_STRING, "s"),
    TypeInputFunction::new(DOMAIN_INPUT, "domain_in", 2276, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(200, "float4in", 700, INPUT_STRING, "i"),
    TypeInputFunction::new(214, "float8in", 701, INPUT_STRING, "i"),
    TypeInputFunction::new(38, "int2in", 21, INPUT_STRING, "i"),
    TypeInputFunction::new(40, "int2vectorin", 22, INPUT_STRING, "i"),
    TypeInputFunction::new(42, "int4in", 23, INPUT_STRING, "i"),
    TypeInputFunction::new(460, "int8in", 20, INPUT_STRING, "i"),
    TypeInputFunction::new(1160, "interval_in", 1186, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(321, "json_in", 114, INPUT_STRING, "i"),
    TypeInputFunction::new(3806, "jsonb_in", 3802, INPUT_STRING, "i"),
    TypeInputFunction::new(34, "namein", 19, INPUT_STRING, "i"),
    TypeInputFunction::new(1701, "numeric_in", 1700, INPUT_WITH_TYPMOD, "i"),
    TypeInputFunction::new(1798, "oidin", 26, INPUT_STRING, "i"),
    TypeInputFunction::new(54, "oidvectorin", 30, INPUT_STRING, "i"),
    TypeInputFunction::new(195, "pg_node_tree_in", 194, INPUT_STRING, "i"),
    TypeInputFunction::new(3834, "range_in", 3831, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(2290, "record_in", 2249, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(2218, "regclassin", 2205, INPUT_STRING, "s"),
    TypeInputFunction::new(44, "regprocin", 24, INPUT_STRING, "s"),
    TypeInputFunction::new(2220, "regtypein", 2206, INPUT_STRING, "s"),
    TypeInputFunction::new(46, "textin", 25, INPUT_STRING, "i"),
    TypeInputFunction::new(1143, "time_in", 1083, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(1312, "timestamp_in", 1114, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(1150, "timestamptz_in", 1184, INPUT_WITH_TYPMOD, "s"),
    TypeInputFunction::new(2952, "uuid_in", 2950, INPUT_STRING, "i"),
    TypeInputFunction::new(1046, "varcharin", 1043, INPUT_WITH_TYPMOD, "i"),
];

pub(crate) fn registered_function_name(oid: i64) -> Option<&'static str> {
    if oid == 0 {
        return Some("-");
    }
    TYPE_INPUT_FUNCTIONS
        .iter()
        .find(|f| f.oid == oid)
        .map(|f| f.name)
        .or_else(|| {
            FUNCTION_INTROSPECTION
                .iter()
                .find(|f| f.oid == oid)
                .map(|f| f.name)
        })
}

fn registered_function_oid(name: &str) -> Option<i64> {
    TYPE_INPUT_FUNCTIONS
        .iter()
        .find(|f| f.name == name)
        .map(|f| f.oid)
        .or_else(|| {
            FUNCTION_INTROSPECTION
                .iter()
                .find(|f| f.name == name)
                .map(|f| f.oid)
        })
}

fn function_rows() -> Vec<Vec<Value>> {
    FUNCTION_INTROSPECTION
        .iter()
        .map(|function| {
            vec![
                Value::Signed(function.oid),
                Value::Text(function.name.into()),
                Value::Signed(function.namespace),
                Value::Text("f".into()),
                Value::Signed(INTERNAL_LANGUAGE_OID),
                Value::Text(function.name.into()),
                Value::Null, // pg_proc.dat declares unnamed input arguments
                Value::Null, // all arguments are IN
                Value::Text(
                    function
                        .input_types
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                Value::Null,                         // no OUT arguments
                Value::Null,                         // no default arguments
                Value::Signed(0),                    // not variadic
                Value::Signed(function.result_type), // declared return identity
                Value::Text("false".into()),         // scalar
                Value::Text("s".into()),             // snapshot-stable introspection
                Value::Text("false".into()),         // handles unknown/NULL OIDs
                Value::Text("false".into()),         // invoker security
                Value::Null,                         // no per-function configuration
                Value::Null,                         // no native PostgreSQL cost model
                Value::Null,                         // owner attached from durable facts
                Value::Null,                         // no native PG row estimate
                Value::Text("false".into()),         // not leakproof
                Value::Text("u".into()),             // no parallel execution contract
                Value::Null,                         // no PostgreSQL transaction xmin
                Value::Null,                         // no PostgreSQL ACL fact
                Value::Signed(function.input_types.len() as i64),
                Value::Signed(0), // no argument defaults
            ]
        })
        .collect()
}

fn sql_function_row(
    mut row: Vec<Value>,
    function: &astersql_session::runtime::PgSqlFunctionDefinition,
    namespace: i64,
) -> ConnResult<Vec<Value>> {
    use astersql_types::pg_array::{PgArray, PgArrayElement};

    let spec = &function.spec;
    row[0] = Value::Signed(function.oid);
    row[1] = Value::Text(function.name.clone());
    row[2] = Value::Signed(namespace);
    row[4] = match spec.language.as_str() {
        "sql" => Value::Signed(SQL_LANGUAGE_OID),
        _ => return Err(ConnError::UnsupportedCommand(0)),
    };
    row[5] = Value::Text(spec.source.clone());
    if let Some(name) = &spec.argument_name {
        let names = PgArray::new(
            25,
            -1,
            vec![1],
            vec![1],
            vec![Some(PgArrayElement::Text(name.clone()))],
        )
        .and_then(|array| array.to_text(b','))
        .map_err(|error| ConnError::Session(error.to_string()))?;
        row[6] = Value::Text(names);
    }
    row[8] = Value::Text(spec.argument_type.to_string());
    row[12] = Value::Signed(spec.return_type.into());
    row[14] = Value::Text("v".into());
    row[16] = Value::Text(spec.security_definer.to_string());
    row[19] = Value::Signed(function.owner);
    Ok(row)
}

// Optional arrays retain their PG element type even without native FDW options.
fn column_catalog_field(relation: &str, name: &str) -> Option<(usize, u8, usize)> {
    let oid = crate::pg_oid::OID_TYPE;
    let internal_char = crate::pg_result::CatalogColumnType::InternalChar as u8;
    let (slot, code) = match (relation, name) {
        ("pg_foreign_table", "ftrelid") => (0, oid),
        ("pg_foreign_table", "ftserver") => (1, oid),
        ("pg_foreign_table", "ftoptions") => {
            (2, crate::pg_result::CatalogColumnType::TextArray as u8)
        }
        ("pg_foreign_server", "oid") => (0, oid),
        ("pg_foreign_server", "srvname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_foreign_server", "srvowner") => (2, oid),
        ("pg_foreign_server", "srvfdw") => (3, oid),
        ("pg_foreign_server", "srvtype") => (4, 253),
        ("pg_foreign_server", "srvversion") => (5, 253),
        ("pg_foreign_server", "srvacl") => (6, crate::pg_result::CatalogColumnType::AclArray as u8),
        ("pg_foreign_server", "srvoptions") => {
            (7, crate::pg_result::CatalogColumnType::TextArray as u8)
        }
        ("pg_foreign_data_wrapper", "oid") => (0, oid),
        ("pg_foreign_data_wrapper", "fdwname") => {
            (1, crate::pg_result::CatalogColumnType::Name as u8)
        }
        ("pg_foreign_data_wrapper", "fdwowner") => (2, oid),
        ("pg_foreign_data_wrapper", "fdwhandler") => (3, oid),
        ("pg_foreign_data_wrapper", "fdwvalidator") => (4, oid),
        ("pg_foreign_data_wrapper", "fdwacl") => {
            (5, crate::pg_result::CatalogColumnType::AclArray as u8)
        }
        ("pg_foreign_data_wrapper", "fdwoptions") => {
            (6, crate::pg_result::CatalogColumnType::TextArray as u8)
        }
        ("pg_collation", "oid") => (0, oid),
        ("pg_collation", "xmin") => (1, 8),
        ("pg_collation", "collname") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_collation", "collcollate") => (3, 253),
        ("pg_collation", "collctype") => (4, 253),
        ("pg_collation", "collowner") => (5, oid),
        ("pg_collation", "collnamespace") => (6, oid),
        ("pg_collation", "collprovider") => (7, internal_char),
        ("pg_collation", "collisdeterministic") => (8, 1),
        ("pg_collation", "collencoding") => (9, 3),
        ("pg_collation", "colllocale") => (10, 253),
        ("pg_opfamily", "oid") => (0, oid),
        ("pg_opfamily", "opfname") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_opfamily", "opfmethod") => (3, oid),
        ("pg_opfamily", "opfowner") => (4, oid),
        ("pg_opfamily", "opfnamespace") => (5, oid),
        ("pg_amop", "oid") => (0, oid),
        ("pg_amop", "amopstrategy") => (1, 2),
        ("pg_amop", "amopopr") => (2, oid),
        ("pg_amop", "amopsortfamily") => (3, oid),
        ("pg_amop", "amopfamily") => (4, oid),
        ("pg_amop", "amoplefttype") => (5, oid),
        ("pg_amop", "amoprighttype") => (6, oid),
        ("pg_amop", "amoppurpose") => (7, crate::pg_result::CatalogColumnType::InternalChar as u8),
        ("pg_amop", "amopmethod") => (8, oid),
        ("pg_amproc", "oid") => (0, oid),
        ("pg_amproc", "amprocnum") => (1, 2),
        ("pg_amproc", "amproc") => (2, oid),
        ("pg_amproc", "amproclefttype") => (3, oid),
        ("pg_amproc", "amprocrighttype") => (4, oid),
        ("pg_amproc", "amprocfamily") => (5, oid),
        ("pg_policy", "oid") => (0, oid),
        ("pg_policy", "polname") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_policy", "polrelid") => (3, oid),
        ("pg_policy", "polpermissive") => (4, 1),
        ("pg_policy", "polroles") => (5, crate::pg_result::CatalogColumnType::OidArray as u8),
        ("pg_policy", "polcmd") => (6, internal_char),
        ("pg_policy", "polqual") => (7, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_policy", "polwithcheck") => (8, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_trigger", "oid") => (0, oid),
        ("pg_trigger", "tgrelid") => (1, oid),
        ("pg_trigger", "tgname") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_trigger", "tgfoid") => (3, oid),
        ("pg_trigger", "tgisinternal") => (4, 1),
        ("pg_rewrite", "oid") => (0, oid),
        ("pg_rewrite", "ev_class") => (1, oid),
        ("pg_rewrite", "rulename") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_rewrite", "ev_type") => (3, internal_char),
        ("pg_rewrite", "ev_enabled") => (4, internal_char),
        ("pg_rewrite", "is_instead") => (5, 1),
        ("pg_rewrite", "ev_qual") => (6, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_rewrite", "ev_action") => (7, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_opclass", "opcname") => (3, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_opclass", "opcintype") => (4, oid),
        ("pg_opclass", "opckeytype") => (5, oid),
        ("pg_opclass", "opcdefault") => (6, 1),
        ("pg_opclass", "opcfamily") => (7, oid),
        ("pg_opclass", "opcowner") => (8, oid),
        ("pg_opclass", "opcnamespace") => (9, oid),
        ("pg_operator", "oid") => (4, oid),
        ("pg_proc", "proacl") => (24, crate::pg_result::CatalogColumnType::AclArray as u8),
        ("pg_depend", "objsubid") => (6, 3),
        ("pg_operator", "xmin") => (5, 8),
        ("pg_operator", "oprname") => (6, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_operator", "oprkind") => (7, internal_char),
        ("pg_operator", "oprcode") => (8, oid),
        ("pg_operator", "oprrest") => (9, oid),
        ("pg_operator", "oprjoin") => (10, oid),
        ("pg_operator", "oprcom") => (11, oid),
        ("pg_operator", "oprnegate") => (12, oid),
        ("pg_operator", "oprcanmerge") => (13, 1),
        ("pg_operator", "oprcanhash") => (14, 1),
        ("pg_operator", "oprowner") => (15, 8),
        ("pg_aggregate", "aggtransfn") => (3, oid),
        ("pg_aggregate", "aggfinalfn") => (4, oid),
        ("pg_aggregate", "agginitval") => (5, 253),
        ("pg_aggregate", "aggsortop") => (6, oid),
        ("pg_aggregate", "aggfinalextra") => (7, 1),
        ("pg_aggregate", "aggtransspace") => (8, 3),
        ("pg_aggregate", "aggmtransfn") => (9, oid),
        ("pg_aggregate", "aggminvtransfn") => (10, oid),
        ("pg_aggregate", "aggmtransspace") => (11, 3),
        ("pg_aggregate", "aggmfinalfn") => (12, oid),
        ("pg_aggregate", "aggmfinalextra") => (13, 1),
        ("pg_aggregate", "aggminitval") => (14, 253),
        ("pg_aggregate", "aggkind") => (15, internal_char),
        ("pg_aggregate", "aggnumdirectargs") => (16, 2),
        ("pg_aggregate", "aggcombinefn") => (17, oid),
        ("pg_aggregate", "aggserialfn") => (18, oid),
        ("pg_aggregate", "aggdeserialfn") => (19, oid),
        ("pg_sequence", "seqrelid") => (0, oid),
        ("pg_sequence", "seqtypid") => (1, oid),
        ("pg_sequence", "seqstart") => (2, 8),
        ("pg_sequence", "seqincrement") => (3, 8),
        ("pg_sequence", "seqmin") => (4, 8),
        ("pg_sequence", "seqmax") => (5, 8),
        ("pg_sequence", "seqcache") => (6, 8),
        ("pg_sequence", "seqcycle") => (7, 1),
        ("pg_opclass", "oid") => (0, oid),
        ("pg_opclass", "opcmethod") => (1, oid),
        ("pg_inherits", "inhrelid") => (0, oid),
        ("pg_inherits", "inhparent") => (1, oid),
        ("pg_inherits", "inhseqno") => (2, 3),
        ("pg_inherits", "inhdetachpending") => (3, 1),
        ("pg_statistic_ext", "oid") => (0, oid),
        ("pg_statistic_ext", "stxrelid") => (1, oid),
        ("pg_statistic_ext", "stxname") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_statistic_ext", "stxnamespace") => (3, oid),
        ("pg_statistic_ext", "stxstattarget") => (6, 2),
        ("pg_statistic_ext", "stxkind") => (
            7,
            crate::pg_result::CatalogColumnType::InternalCharArray as u8,
        ),
        ("pg_publication", "oid") => (0, oid),
        ("pg_publication", "pubname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_publication", "puballtables") => (3, 1),
        ("pg_publication_namespace", "pnpubid") => (1, oid),
        ("pg_publication_namespace", "pnnspid") => (2, oid),
        ("pg_publication_rel", "prpubid") => (1, oid),
        ("pg_publication_rel", "prrelid") => (2, oid),
        ("pg_publication_rel", "prqual") => {
            (3, crate::pg_result::CatalogColumnType::PgNodeTree as u8)
        }
        ("pg_publication_rel", "prattrs") => {
            (4, crate::pg_result::CatalogColumnType::Int2Vector as u8)
        }
        // Ordinary persistent tables read the saved declaration from this execution snapshot.
        ("pg_class", "reloptions") => (
            CLASS_RELOPTIONS,
            crate::pg_result::CatalogColumnType::TextArray as u8,
        ),
        ("pg_class", "xmin") => (4, crate::pg_result::CatalogColumnType::Xid as u8),
        ("pg_class", "reltablespace") => (14, oid),
        ("pg_class", "relam") => (15, oid),
        ("pg_class", "reltuples") => (CLASS_RELTUPLES, 4),
        // KV index storage has no PostgreSQL relation pages. The catalog
        // row's default SQL NULL preserves pgJDBC's int4 PAGES field.
        ("pg_class", "relpages") => (CLASS_RELPAGES, 3),
        ("pg_class", "relchecks") => (16, 2),
        ("pg_class", "relhasindex") => (17, 1),
        ("pg_class", "relhasrules") => (18, 1),
        ("pg_class", "relhastriggers") => (19, 1),
        ("pg_class", "relrowsecurity") => (20, 1),
        ("pg_class", "relforcerowsecurity") => (21, 1),
        ("pg_class", "reltoastrelid") => (22, oid),
        ("pg_class", "reloftype") => (23, oid),
        ("pg_class", "relreplident") => (24, internal_char),
        ("pg_class", "relpersistence") => (7, internal_char),
        ("pg_class", "relispartition") => (8, 1),
        ("pg_class", "relpartbound") => (25, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_settings", "name") => (0, 253),
        ("pg_settings", "setting") => (1, 253),
        ("pg_indexes", field) => {
            let attribute = SYSTEM_CATALOG_ATTRIBUTES
                .iter()
                .find(|entry| entry.relation == "pg_indexes" && entry.name == field)?;
            (
                attribute.slot,
                if attribute.type_oid == 19 {
                    crate::pg_result::CatalogColumnType::Name as u8
                } else {
                    253
                },
            )
        }
        ("pg_am", "oid") => (0, oid),
        ("pg_am", "amname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_am", "amtype") => (3, internal_char),
        ("pg_class", "relowner") => (11, oid),
        ("pg_class", "relacl") => (13, crate::pg_result::CatalogColumnType::AclArray as u8),
        ("pg_depend", "classid") => (0, oid),
        ("pg_depend", "objid") => (1, oid),
        ("pg_depend", "refclassid") => (2, oid),
        ("pg_depend", "refobjid") => (3, oid),
        ("pg_depend", "refobjsubid") => (4, 3),
        ("pg_depend", "deptype") => (5, internal_char),
        ("pg_operator", "oprleft") => (0, oid),
        ("pg_operator", "oprright") => (1, oid),
        ("pg_operator", "oprresult") => (2, oid),
        ("pg_operator", "oprnamespace") => (3, oid),
        ("pg_aggregate", "aggfnoid") => (0, oid),
        ("pg_aggregate", "aggtranstype") => (1, oid),
        ("pg_aggregate", "aggmtranstype") => (2, oid),
        ("pg_proc", "proargnames") => (6, crate::pg_result::CatalogColumnType::TextArray as u8),
        ("pg_proc", "proargmodes") => (
            7,
            crate::pg_result::CatalogColumnType::InternalCharArray as u8,
        ),
        ("pg_proc", "proargtypes") => (8, crate::pg_result::CatalogColumnType::OidVector as u8),
        ("pg_proc", "proallargtypes") => (9, crate::pg_result::CatalogColumnType::OidArray as u8),
        ("pg_proc", "proargdefaults") => {
            (10, crate::pg_result::CatalogColumnType::PgNodeTree as u8)
        }
        ("pg_proc", "provariadic") => (11, oid),
        ("pg_proc", "prorettype") => (12, oid),
        ("pg_proc", "proretset") => (13, 1),
        ("pg_proc", "provolatile") => (14, internal_char),
        ("pg_proc", "proisstrict") => (15, 1),
        ("pg_proc", "prosecdef") => (16, 1),
        ("pg_proc", "proconfig") => (17, crate::pg_result::CatalogColumnType::TextArray as u8),
        // No native cost model or MVCC identity exists for adapter primitives.
        // Reject at binding, including queries that would otherwise return no rows.
        ("pg_proc", "procost" | "prorows" | "xmin") => return None,
        ("pg_proc", "proowner") => (19, oid),
        ("pg_proc", "proleakproof") => (21, 1),
        ("pg_proc", "proparallel") => (22, internal_char),
        ("pg_proc", "oid") => (0, oid),
        ("pg_proc", "proname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_proc", "pronamespace") => (2, oid),
        ("pg_proc", "prokind") => (3, internal_char),
        ("pg_proc", "prolang") => (4, oid),
        ("pg_proc", "prosrc") => (5, 253),
        ("pg_proc", "pronargs") => (25, 2),
        ("pg_proc", "pronargdefaults") => (26, 2),
        ("pg_language", "oid") => (0, oid),
        ("pg_language", "lanname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_language", "lanowner") => (2, oid),
        ("pg_language", "lanacl") => (3, crate::pg_result::CatalogColumnType::AclArray as u8),
        ("pg_index", "indexrelid") => (0, oid),
        ("pg_index", "indrelid") => (1, oid),
        ("pg_index", "indnatts") => (2, 2),
        ("pg_index", "indnkeyatts") => (3, 2),
        ("pg_index", "indisunique") => (4, 1),
        ("pg_index", "indisprimary") => (5, 1),
        ("pg_index", "indnullsnotdistinct") => (6, 1),
        ("pg_index", "indkey") => (7, crate::pg_result::CatalogColumnType::Int2Vector as u8),
        ("pg_index", "indoption") => (8, crate::pg_result::CatalogColumnType::Int2Vector as u8),
        ("pg_index", "indclass") => (9, crate::pg_result::CatalogColumnType::OidVector as u8),
        ("pg_index", "indcollation") => (10, crate::pg_result::CatalogColumnType::OidVector as u8),
        ("pg_index", "indexprs") => (11, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_index", "indpred") => (12, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_index", "indisvalid") => (13, 1),
        ("pg_index", "indisready") => (14, 1),
        ("pg_index", "indisexclusion") => (15, 1),
        ("pg_index", "indimmediate") => (16, 1),
        ("pg_index", "indisclustered") => (17, 1),
        ("pg_index", "indcheckxmin") => (18, 1),
        ("pg_index", "indislive") => (19, 1),
        ("pg_index", "indisreplident") => (20, 1),
        ("pg_constraint", "oid") => (0, oid),
        ("pg_constraint", "conname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_constraint", "contype") => (2, internal_char),
        ("pg_constraint", "conrelid") => (3, oid),
        ("pg_constraint", "connamespace") => (4, oid),
        ("pg_constraint", "conkey") => (5, crate::pg_result::CatalogColumnType::Int2Array as u8),
        ("pg_constraint", "conindid") => (6, oid),
        ("pg_constraint", "confrelid") => (7, oid),
        ("pg_constraint", "confkey") => (8, crate::pg_result::CatalogColumnType::Int2Array as u8),
        ("pg_constraint", "confupdtype") => (9, internal_char),
        ("pg_constraint", "confdeltype") => (10, internal_char),
        ("pg_constraint", "confmatchtype") => (22, internal_char),
        ("pg_constraint", "convalidated") => (23, 1),
        ("pg_constraint", "conenforced") => (24, 1),
        ("pg_constraint", "conislocal") => (25, 1),
        ("pg_constraint", "coninhcount") => (26, 2),
        ("pg_constraint", "conparentid") => (27, oid),
        ("pg_constraint", "contypid") => (28, oid),
        ("pg_constraint", "conperiod") => (29, 1),
        ("pg_constraint", "confdelsetcols") => {
            (30, crate::pg_result::CatalogColumnType::Int2Array as u8)
        }
        ("pg_constraint", "conpfeqop") => (31, crate::pg_result::CatalogColumnType::OidArray as u8),
        ("pg_constraint", "conppeqop") => (32, crate::pg_result::CatalogColumnType::OidArray as u8),
        ("pg_constraint", "conffeqop") => (33, crate::pg_result::CatalogColumnType::OidArray as u8),
        ("pg_constraint", "condeferrable") => (11, 1),
        ("pg_constraint", "condeferred") => (12, 1),
        ("pg_constraint", "connoinherit") => (13, 1),
        ("pg_constraint", "conbin") => (14, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_constraint", "conexclop") => (15, crate::pg_result::CatalogColumnType::OidArray as u8),
        ("pg_constraint", "xmin") => (16, crate::pg_result::CatalogColumnType::Xid as u8),
        ("pg_attribute", "attrelid") => (0, oid),
        ("pg_attribute", "attnum") => (1, 2),
        ("pg_attribute", "attname") => (2, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_attribute", "atttypid") => (3, oid),
        ("pg_attribute", "atttypmod") => (4, 3),
        ("pg_attribute", "attndims") => (5, 2),
        ("pg_attribute", "attnotnull") => (6, 1),
        ("pg_attribute", "attisdropped") => (7, 1),
        ("pg_attribute", "attislocal") => (8, 1),
        ("pg_attribute", "attidentity") => (9, internal_char),
        ("pg_attribute", "attgenerated") => (10, internal_char),
        ("pg_attribute", "attfdwoptions") => {
            (11, crate::pg_result::CatalogColumnType::TextArray as u8)
        }
        ("pg_attribute", "atthasdef") => (12, 1),
        ("pg_attribute", "xmin") => (13, crate::pg_result::CatalogColumnType::Xid as u8),
        ("pg_attribute", "attcollation") => (15, oid),
        ("pg_attribute", "attlen") => (16, 2),
        ("pg_type", "typcollation") => (21, oid),
        ("pg_type", "typinput") => (22, crate::pg_result::CatalogColumnType::Regproc as u8),
        ("pg_attribute", "attacl") => (14, crate::pg_result::CatalogColumnType::AclArray as u8),
        ("pg_attrdef", "oid") => (3, oid),
        ("pg_attrdef", "adrelid") => (0, oid),
        ("pg_attrdef", "adnum") => (1, 2),
        ("pg_attrdef", "adbin") => (2, crate::pg_result::CatalogColumnType::PgNodeTree as u8),
        ("pg_type", "oid") => (0, oid),
        ("pg_type", "typname") => (1, crate::pg_result::CatalogColumnType::Name as u8),
        ("pg_type", "typnamespace") => (2, oid),
        ("pg_type", "typtype") => (3, internal_char),
        ("pg_type", "typcategory") => (4, internal_char),
        ("pg_type", "typrelid") => (5, oid),
        ("pg_type", "typbasetype") => (6, oid),
        ("pg_type", "typtypmod") => (7, 3),
        ("pg_type", "typndims") => (8, 3),
        ("pg_type", "typdefault") => (9, 253),
        ("pg_type", "typnotnull") => (10, 1),
        ("pg_type", "typowner") => (11, oid),
        // Type ACL facts are independent of explicit ownership.
        ("pg_type", "typacl") => (20, crate::pg_result::CatalogColumnType::AclArray as u8),
        ("pg_type", "typarray") => (16, oid),
        ("pg_type", "typdelim") => (17, internal_char),
        ("pg_type", "typlen") => (18, 2),
        ("pg_type", "typbyval") => (19, 1),
        ("pg_type", "typelem") => (12, oid),
        ("pg_type", "typisdefined") => (13, 1),
        ("pg_type", "xmin") => (14, 8),
        _ => return None,
    };
    Some((
        slot,
        code,
        if code == 1 {
            astersql_parser_mysql::r#type::IsBooleanFlag
        } else {
            0
        },
    ))
}

// PostgreSQL 18.6 standard 64-bit build registry, not the engine's storage layout.
// Include every declaration/result identity and its explicit array partner.
// Vectors and name retain their actual category/typelem; record is a pseudo type.
struct BuiltinType {
    oid: i64,
    name: &'static str,
    display: &'static str,
    category: &'static str,
    kind: &'static str,
    element: i64,
    array: i64,
    length: i64,
    by_value: bool,
    input: i64,
}
// Reuse the catalog's registered identities; ownership is persisted by the
// initializer, not derived from these declarations during a catalog read.
pub(crate) fn builtin_type_identities() -> Vec<(i64, &'static str, i64, bool)> {
    COLUMN_TYPES
        .iter()
        .map(|t| (t.oid, t.name, t.array, t.category == "A"))
        .collect()
}

const COLUMN_TYPES: &[BuiltinType] = &[
    BuiltinType {
        oid: 194,
        input: 195,
        name: "pg_node_tree",
        display: "pg_node_tree",
        category: "S",
        kind: "b",
        element: 0,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 16,
        input: 1242,
        name: "bool",
        display: "boolean",
        category: "B",
        kind: "b",
        element: 0,
        array: 1000,
        length: 1,
        by_value: true,
    },
    BuiltinType {
        oid: 17,
        input: 1244,
        name: "bytea",
        display: "bytea",
        category: "U",
        kind: "b",
        element: 0,
        array: 1001,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 18,
        input: 1245,
        name: "char",
        display: "\"char\"",
        category: "Z",
        kind: "b",
        element: 0,
        array: 1002,
        length: 1,
        by_value: true,
    },
    BuiltinType {
        oid: 19,
        input: 34,
        name: "name",
        display: "name",
        category: "S",
        kind: "b",
        element: 18,
        array: 1003,
        length: 64,
        by_value: false,
    },
    BuiltinType {
        oid: 20,
        input: 460,
        name: "int8",
        display: "bigint",
        category: "N",
        kind: "b",
        element: 0,
        array: 1016,
        length: 8,
        by_value: true,
    },
    BuiltinType {
        oid: 21,
        input: 38,
        name: "int2",
        display: "smallint",
        category: "N",
        kind: "b",
        element: 0,
        array: 1005,
        length: 2,
        by_value: true,
    },
    BuiltinType {
        oid: 22,
        input: 40,
        name: "int2vector",
        display: "int2vector",
        category: "A",
        kind: "b",
        element: 21,
        array: 1006,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 23,
        input: 42,
        name: "int4",
        display: "integer",
        category: "N",
        kind: "b",
        element: 0,
        array: 1007,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 24,
        input: 44,
        name: "regproc",
        display: "regproc",
        category: "N",
        kind: "b",
        element: 0,
        array: 1008,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 25,
        input: 46,
        name: "text",
        display: "text",
        category: "S",
        kind: "b",
        element: 0,
        array: 1009,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 26,
        input: 1798,
        name: "oid",
        display: "oid",
        category: "N",
        kind: "b",
        element: 0,
        array: 1028,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 28,
        input: 50,
        name: "xid",
        display: "xid",
        category: "U",
        kind: "b",
        element: 0,
        array: 1011,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 30,
        input: 54,
        name: "oidvector",
        display: "oidvector",
        category: "A",
        kind: "b",
        element: 26,
        array: 1013,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 114,
        input: 321,
        name: "json",
        display: "json",
        category: "U",
        kind: "b",
        element: 0,
        array: 199,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 199,
        input: 750,
        name: "_json",
        display: "json[]",
        category: "A",
        kind: "b",
        element: 114,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 700,
        input: 200,
        name: "float4",
        display: "real",
        category: "N",
        kind: "b",
        element: 0,
        array: 1021,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 701,
        input: 214,
        name: "float8",
        display: "double precision",
        category: "N",
        kind: "b",
        element: 0,
        array: 1022,
        length: 8,
        by_value: true,
    },
    BuiltinType {
        oid: 1000,
        input: 750,
        name: "_bool",
        display: "boolean[]",
        category: "A",
        kind: "b",
        element: 16,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1001,
        input: 750,
        name: "_bytea",
        display: "bytea[]",
        category: "A",
        kind: "b",
        element: 17,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1002,
        input: 750,
        name: "_char",
        display: "\"char\"[]",
        category: "A",
        kind: "b",
        element: 18,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1003,
        input: 750,
        name: "_name",
        display: "name[]",
        category: "A",
        kind: "b",
        element: 19,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1005,
        input: 750,
        name: "_int2",
        display: "smallint[]",
        category: "A",
        kind: "b",
        element: 21,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1006,
        input: 750,
        name: "_int2vector",
        display: "int2vector[]",
        category: "A",
        kind: "b",
        element: 22,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1007,
        input: 750,
        name: "_int4",
        display: "integer[]",
        category: "A",
        kind: "b",
        element: 23,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1008,
        input: 750,
        name: "_regproc",
        display: "regproc[]",
        category: "A",
        kind: "b",
        element: 24,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1009,
        input: 750,
        name: "_text",
        display: "text[]",
        category: "A",
        kind: "b",
        element: 25,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1013,
        input: 750,
        name: "_oidvector",
        display: "oidvector[]",
        category: "A",
        kind: "b",
        element: 30,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1014,
        input: 750,
        name: "_bpchar",
        display: "character[]",
        category: "A",
        kind: "b",
        element: 1042,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1015,
        input: 750,
        name: "_varchar",
        display: "character varying[]",
        category: "A",
        kind: "b",
        element: 1043,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1016,
        input: 750,
        name: "_int8",
        display: "bigint[]",
        category: "A",
        kind: "b",
        element: 20,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1021,
        input: 750,
        name: "_float4",
        display: "real[]",
        category: "A",
        kind: "b",
        element: 700,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1022,
        input: 750,
        name: "_float8",
        display: "double precision[]",
        category: "A",
        kind: "b",
        element: 701,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1028,
        input: 750,
        name: "_oid",
        display: "oid[]",
        category: "A",
        kind: "b",
        element: 26,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1011,
        input: 750,
        name: "_xid",
        display: "xid[]",
        category: "A",
        kind: "b",
        element: 28,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1033,
        input: 1031,
        name: "aclitem",
        display: "aclitem",
        category: "U",
        kind: "b",
        element: 0,
        array: 1034,
        length: 16,
        by_value: false,
    },
    BuiltinType {
        oid: 1034,
        input: 750,
        name: "_aclitem",
        display: "aclitem[]",
        category: "A",
        kind: "b",
        element: 1033,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1042,
        input: 1044,
        name: "bpchar",
        display: "character",
        category: "S",
        kind: "b",
        element: 0,
        array: 1014,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1043,
        input: 1046,
        name: "varchar",
        display: "character varying",
        category: "S",
        kind: "b",
        element: 0,
        array: 1015,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1082,
        input: 1084,
        name: "date",
        display: "date",
        category: "D",
        kind: "b",
        element: 0,
        array: 1182,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 1083,
        input: 1143,
        name: "time",
        display: "time without time zone",
        category: "D",
        kind: "b",
        element: 0,
        array: 1183,
        length: 8,
        by_value: true,
    },
    BuiltinType {
        oid: 1114,
        input: 1312,
        name: "timestamp",
        display: "timestamp without time zone",
        category: "D",
        kind: "b",
        element: 0,
        array: 1115,
        length: 8,
        by_value: true,
    },
    BuiltinType {
        oid: 1115,
        input: 750,
        name: "_timestamp",
        display: "timestamp without time zone[]",
        category: "A",
        kind: "b",
        element: 1114,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1182,
        input: 750,
        name: "_date",
        display: "date[]",
        category: "A",
        kind: "b",
        element: 1082,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1183,
        input: 750,
        name: "_time",
        display: "time without time zone[]",
        category: "A",
        kind: "b",
        element: 1083,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1184,
        input: 1150,
        name: "timestamptz",
        display: "timestamp with time zone",
        category: "D",
        kind: "b",
        element: 0,
        array: 1185,
        length: 8,
        by_value: true,
    },
    BuiltinType {
        oid: 1185,
        input: 750,
        name: "_timestamptz",
        display: "timestamp with time zone[]",
        category: "A",
        kind: "b",
        element: 1184,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1186,
        input: 1160,
        name: "interval",
        display: "interval",
        category: "T",
        kind: "b",
        element: 0,
        array: 1187,
        length: 16,
        by_value: false,
    },
    BuiltinType {
        oid: 1187,
        input: 750,
        name: "_interval",
        display: "interval[]",
        category: "A",
        kind: "b",
        element: 1186,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1231,
        input: 750,
        name: "_numeric",
        display: "numeric[]",
        category: "A",
        kind: "b",
        element: 1700,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 1700,
        input: 1701,
        name: "numeric",
        display: "numeric",
        category: "N",
        kind: "b",
        element: 0,
        array: 1231,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 2205,
        input: 2218,
        name: "regclass",
        display: "regclass",
        category: "N",
        kind: "b",
        element: 0,
        array: 2210,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 2206,
        input: 2220,
        name: "regtype",
        display: "regtype",
        category: "N",
        kind: "b",
        element: 0,
        array: 2211,
        length: 4,
        by_value: true,
    },
    BuiltinType {
        oid: 2210,
        input: 750,
        name: "_regclass",
        display: "regclass[]",
        category: "A",
        kind: "b",
        element: 2205,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 2211,
        input: 750,
        name: "_regtype",
        display: "regtype[]",
        category: "A",
        kind: "b",
        element: 2206,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 2249,
        input: 2290,
        name: "record",
        display: "record",
        category: "P",
        kind: "p",
        element: 0,
        array: 2287,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 2287,
        input: 750,
        name: "_record",
        display: "record[]",
        category: "P",
        kind: "p",
        element: 2249,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 2950,
        input: 2952,
        name: "uuid",
        display: "uuid",
        category: "U",
        kind: "b",
        element: 0,
        array: 2951,
        length: 16,
        by_value: false,
    },
    BuiltinType {
        oid: 2951,
        input: 750,
        name: "_uuid",
        display: "uuid[]",
        category: "A",
        kind: "b",
        element: 2950,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 3802,
        input: 3806,
        name: "jsonb",
        display: "jsonb",
        category: "U",
        kind: "b",
        element: 0,
        array: 3807,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 3807,
        input: 750,
        name: "_jsonb",
        display: "jsonb[]",
        category: "A",
        kind: "b",
        element: 3802,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 3904,
        input: 3834,
        name: "int4range",
        display: "int4range",
        category: "R",
        kind: "r",
        element: 0,
        array: 3905,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 3905,
        input: 750,
        name: "_int4range",
        display: "int4range[]",
        category: "A",
        kind: "b",
        element: 3904,
        array: 0,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 3906,
        input: 3834,
        name: "numrange",
        display: "numrange",
        category: "R",
        kind: "r",
        element: 0,
        array: 3907,
        length: -1,
        by_value: false,
    },
    BuiltinType {
        oid: 3907,
        input: 750,
        name: "_numrange",
        display: "numrange[]",
        category: "A",
        kind: "b",
        element: 3906,
        array: 0,
        length: -1,
        by_value: false,
    },
];

// Match PG18 information_schema helpers using the canonical declaration, never
// native display widths. The listener accepts only UTF8 (pg_conn startup), whose
// maximum encoded character length is four bytes. Arrays have no scalar sizes.
fn standard_column_size(row: &mut [Value], oid: i64, modifier: i64) -> ConnResult<()> {
    let number = |n: i64| -> ConnResult<Value> {
        i32::try_from(n)
            .map(|n| Value::Signed(i64::from(n)))
            .map_err(|_| ConnError::UnsupportedCommand(0))
    };
    if matches!(oid, 1042 | 1043) && modifier != -1 {
        row[8] = number(modifier - 4)?;
    } else if matches!(oid, 1560 | 1562) && modifier != -1 {
        row[8] = number(modifier)?;
    }
    if matches!(oid, 25 | 1042 | 1043) {
        row[9] = number(if modifier == -1 {
            1 << 30
        } else {
            (modifier - 4)
                .checked_mul(4)
                .ok_or(ConnError::UnsupportedCommand(0))?
        })?;
    }
    if let Some(precision) = match oid {
        21 => Some(16),
        23 => Some(32),
        20 => Some(64),
        700 => Some(24),
        701 => Some(53),
        1700 if modifier != -1 => Some(((modifier - 4) >> 16) & 0xffff),
        _ => None,
    } {
        row[10] = number(precision)?;
    }
    if matches!(oid, 20 | 21 | 23 | 700 | 701 | 1700) {
        row[11] = number(if oid == 1700 { 10 } else { 2 })?;
    }
    if matches!(oid, 20 | 21 | 23) {
        row[12] = number(0)?;
    }
    // PG18's information_schema helper exposes the low sixteen bits, including
    // the encoded negative numeric scale, rather than format_type's signed scale.
    if oid == 1700 && modifier != -1 {
        row[12] = number((modifier - 4) & 0xffff)?;
    }
    if let Some(precision) = match oid {
        1082 => Some(0),
        1083 | 1114 | 1184 | 1266 => Some(if modifier < 0 { 6 } else { modifier }),
        1186 => Some(if modifier < 0 || modifier & 0xffff == 0xffff {
            6
        } else {
            modifier & 0xffff
        }),
        _ => None,
    } {
        row[13] = number(precision)?;
    }
    if oid == 1186 && modifier >= 0 {
        let formatted = format_column_type(oid, Some(modifier))?;
        // The upstream substring includes a trailing fractional precision when
        // it follows a field range, e.g. DAY TO SECOND(2).
        let fields = formatted
            .strip_prefix("interval")
            .ok_or(ConnError::UnsupportedCommand(0))?;
        if fields.starts_with(' ') {
            row[14] = Value::Text(fields.trim_start().to_ascii_uppercase());
        }
    }
    Ok(())
}

fn native_column_type(column: &astersql_meta_model::ColumnInfo) -> ConnResult<(i64, i64)> {
    use astersql_parser_mysql::r#type as mysql;
    let tp = &column.FieldType;
    if tp.IsArray() && tp.PostgreSQLArrayElement().is_none() {
        return Err(ConnError::UnsupportedCommand(0));
    }
    if let Some(element) = tp.PostgreSQLArrayElement() {
        let mut scalar = column.clone();
        // Array storage is textual; the declaration carries its actual element identity.
        let mut field = astersql_types::field::ast::NewFieldType(match element.oid() {
            21 => mysql::TypeShort,
            23 => mysql::TypeLong,
            20 => mysql::TypeLonglong,
            1700 => mysql::TypeNewDecimal,
            1083 => mysql::TypeDuration,
            1114 => mysql::TypeDatetime,
            1184 => mysql::TypePgTimestampTz,
            1186 => mysql::TypePgInterval,
            _ => mysql::TypeVarString,
        });
        field.SetFlen(tp.GetFlen());
        field.SetDecimal(tp.GetDecimal());
        field.SetPostgreSQLDeclaration();
        if matches!(element.oid(), 1042 | 1043) {
            field.SetPostgreSQLTextOid(element.oid());
        }
        scalar.FieldType = field;
        let modifier = if matches!(
            element.oid(),
            1042 | 1043 | 1700 | 1083 | 1114 | 1184 | 1186
        ) {
            native_column_type(&scalar)?.1
        } else {
            -1
        };
        return Ok((i64::from(element.array_oid()), modifier));
    }
    if let Some(oid) = tp.PostgreSQLTextOid() {
        let modifier = if matches!(oid, 1042 | 1043) && tp.GetFlen() >= 0 {
            i64::try_from(tp.GetFlen())
                .ok()
                .and_then(|n| n.checked_add(4))
                .filter(|n| *n <= i64::from(i32::MAX))
                .ok_or(ConnError::UnsupportedCommand(0))?
        } else {
            -1
        };
        return Ok((i64::from(oid), modifier));
    }
    if column.GetFlag() & mysql::IsBooleanFlag != 0 {
        return Ok((16, -1));
    }
    let unsigned = mysql::HasUnsignedFlag(column.GetFlag());
    let mut modifier = -1;
    let oid = match column.GetType() {
        1 | 13 => 21,
        2 => {
            if unsigned {
                23
            } else {
                21
            }
        }
        3 => {
            if unsigned {
                20
            } else {
                23
            }
        }
        9 => 23,
        8 => {
            if unsigned {
                1700
            } else {
                20
            }
        }
        4 => 700,
        5 => 701,
        0 | 246 => {
            let precision =
                i64::try_from(column.GetFlen()).map_err(|_| ConnError::UnsupportedCommand(0))?;
            let scale =
                i64::try_from(column.GetDecimal()).map_err(|_| ConnError::UnsupportedCommand(0))?;
            if tp.IsPostgreSQLDeclaration() && precision == -1 && scale == -1 {
                return Ok((1700, -1));
            }
            if if tp.IsPostgreSQLDeclaration() {
                !(1..=1000).contains(&precision) || !(-1000..=1000).contains(&scale)
            } else {
                !(1..=65).contains(&precision) || !(0..=precision).contains(&scale)
            } {
                return Err(ConnError::UnsupportedCommand(0));
            }
            modifier = 4 + (precision << 16) + (scale & 0x7ff);
            1700
        }
        15 | 253 | 254 => {
            if column.GetCharset() == "binary" {
                17
            } else {
                let length = i64::try_from(column.GetFlen())
                    .map_err(|_| ConnError::UnsupportedCommand(0))?;
                if length <= 0 || length > i64::from(i32::MAX) - 4 {
                    return Err(ConnError::UnsupportedCommand(0));
                }
                modifier = length + 4;
                if column.GetType() == 254 { 1042 } else { 1043 }
            }
        }
        249..=252 => {
            if column.GetCharset() == "binary" {
                17
            } else {
                25
            }
        }
        10 | 14 => 1082,
        11 => {
            modifier =
                i64::try_from(column.GetDecimal()).map_err(|_| ConnError::UnsupportedCommand(0))?;
            if !(-1..=6).contains(&modifier) || modifier == -1 && !tp.IsPostgreSQLDeclaration() {
                return Err(ConnError::UnsupportedCommand(0));
            }
            1083
        }
        7 | 12 => {
            modifier =
                i64::try_from(column.GetDecimal()).map_err(|_| ConnError::UnsupportedCommand(0))?;
            if !(-1..=6).contains(&modifier) || modifier == -1 && !tp.IsPostgreSQLDeclaration() {
                return Err(ConnError::UnsupportedCommand(0));
            }
            1114
        }
        mysql::TypePgTimestampTz => {
            modifier = column.GetDecimal() as i64;
            1184
        }
        mysql::TypePgInterval => {
            modifier = if column.GetFlen() < 0 && column.GetDecimal() < 0 {
                -1
            } else {
                ((if column.GetFlen() < 0 {
                    0x7fff
                } else {
                    column.GetFlen() as i64
                }) << 16)
                    | if column.GetDecimal() < 0 {
                        0xffff
                    } else {
                        column.GetDecimal() as i64
                    }
            };
            1186
        }
        mysql::TypePgUuid => 2950,
        mysql::TypePgJson => 114,
        mysql::TypePgJsonb => 3802,
        mysql::TypePgName => 19,
        mysql::TypePgRegtype => 2206,
        mysql::TypePgInt4Range => 3904,
        mysql::TypePgNumRange => 3906,
        245 => 114,
        // Enums and sets need identities/labels not provided by this compatibility phase.
        _ => return Err(ConnError::UnsupportedCommand(0)),
    };
    if column.GetType() == 8 && unsigned {
        modifier = 4 + (20 << 16);
    }
    Ok((oid, modifier))
}

// Known PostgreSQL 18.6 builtin identities outside COLUMN_TYPES. Source:
// src/include/catalog/pg_type.dat (including array_type_oid); no type rows are
// synthesized from this list. It only distinguishes unsupported from unknown.
const PG18_UNMAPPED_TYPE_OIDS: &[i64] = &[
    24, 27, 28, 29, 32, 71, 75, 81, 83, 142, 143, 210, 269, 270, 271, 272, 273, 325, 600, 601, 602,
    603, 604, 628, 629, 650, 651, 705, 718, 719, 774, 775, 790, 791, 829, 869, 1008, 1010, 1011,
    1012, 1017, 1018, 1019, 1020, 1027, 1040, 1041, 1263, 1266, 1270, 1560, 1561, 1562, 1563, 1790,
    2201, 2202, 2203, 2204, 2207, 2208, 2209, 2275, 2276, 2277, 2278, 2279, 2280, 2281, 2283, 2776,
    2949, 2970, 3115, 3220, 3221, 3310, 3361, 3402, 3500, 3614, 3615, 3642, 3643, 3644, 3645, 3734,
    3735, 3769, 3770, 3831, 3838, 3908, 3909, 3910, 3911, 3912, 3913, 3926, 3927, 4072, 4073, 4089,
    4090, 4096, 4097, 4191, 4192, 4451, 4532, 4533, 4534, 4535, 4536, 4537, 4538, 4600, 4601, 5017,
    5038, 5039, 5069, 5077, 5078, 5079, 5080, 6150, 6151, 6152, 6153, 6155, 6157,
];

fn format_column_type(oid: i64, modifier: Option<i64>) -> ConnResult<String> {
    u32::try_from(oid).map_err(|_| ConnError::Session("PG oid conversion out of range".into()))?;
    if let Some(modifier) = modifier {
        i32::try_from(modifier)
            .map_err(|_| ConnError::Session("PG oid conversion out of range".into()))?;
    }
    if oid == 0 {
        return Ok("-".into());
    }
    let Some(builtin) = COLUMN_TYPES.iter().find(|t| t.oid == oid) else {
        // PostgreSQL 18.6 pg_type.dat identities include generated array OIDs.
        // A known but unregistered builtin must not masquerade as nonexistent.
        if PG18_UNMAPPED_TYPE_OIDS.contains(&oid) {
            return Err(ConnError::UnsupportedCommand(0));
        }
        return Ok("???".into());
    };
    if builtin.category == "A" && builtin.name.starts_with('_') {
        return Ok(format!(
            "{}[]",
            format_column_type(builtin.element, modifier)?
        ));
    }
    let name = builtin.display;
    let Some(modifier) = modifier else {
        return Ok(name.into());
    };
    if modifier < 0 {
        return Ok(if oid == 1042 {
            "bpchar".into()
        } else {
            name.into()
        });
    }
    Ok(match oid {
        1186 => {
            // intervaltypmodout in PostgreSQL 18.6 timestamp.c: the upper
            // bits select fields, the lower bits carry optional precision.
            let fields = match (modifier >> 16) & 0x7fff {
                4 => " year",
                2 => " month",
                8 => " day",
                1024 => " hour",
                2048 => " minute",
                4096 => " second",
                6 => " year to month",
                1032 => " day to hour",
                3080 => " day to minute",
                7176 => " day to second",
                3072 => " hour to minute",
                7168 => " hour to second",
                6144 => " minute to second",
                32767 => "",
                _ => return Err(ConnError::UnsupportedCommand(0)),
            };
            let precision = modifier & 0xffff;
            if precision == 0xffff {
                format!("interval{fields}")
            } else {
                format!("interval{fields}({precision})")
            }
        }
        1042 | 1043 if modifier >= 4 => format!("{name}({})", modifier - 4),
        1700 if modifier >= 4 => {
            let n = modifier - 4;
            let precision = (n >> 16) & 0xffff;
            // PG encodes a signed 11-bit scale (including negative scales).
            let scale = ((n & 0x7ff) ^ 1024) - 1024;
            format!("numeric({precision},{scale})")
        }
        1083 if (0..=6).contains(&modifier) => format!("time({modifier}) without time zone"),
        1114 if (0..=6).contains(&modifier) => format!("timestamp({modifier}) without time zone"),
        1184 if (0..=6).contains(&modifier) => format!("timestamp({modifier}) with time zone"),
        1042 | 1043 | 1083 | 1700 | 1114 | 1184 => return Err(ConnError::UnsupportedCommand(0)),
        _ => name.into(),
    })
}

fn column_default(
    column: &astersql_meta_model::ColumnInfo,
    oid: i64,
) -> ConnResult<Option<String>> {
    use astersql_meta_model::DefaultValue;
    if !column.GeneratedExprString.is_empty() {
        // Native expression text is never exposed or parsed as PostgreSQL SQL.
        return Err(ConnError::UnsupportedCommand(0));
    }
    let Some(value) = column.GetDefaultValue() else {
        return Ok(None);
    };
    let text = match value {
        // Native TRUE/FALSE defaults are numeric constants on integer columns;
        // their value does not establish the column's PostgreSQL identity.
        DefaultValue::Bool(v) if matches!(oid, 20 | 21 | 23) => i32::from(v).to_string(),
        DefaultValue::Bool(v) => v.to_string(),
        DefaultValue::Int(v) => v.to_string(),
        DefaultValue::Uint(v) => v.to_string(),
        DefaultValue::Float(v) if v.is_finite() => v.to_string(),
        DefaultValue::Float(_) => return Err(ConnError::UnsupportedCommand(0)),
        DefaultValue::String(v) => {
            String::from_utf8(v).map_err(|_| ConnError::UnsupportedCommand(0))?
        }
    };
    if column.DefaultIsExpr
        || matches!(oid, 1114 | 1184) && text.to_uppercase().starts_with("CURRENT_TIMESTAMP")
    {
        let mut upper = text.to_uppercase();
        if upper == "CURRENT_TIMESTAMP()" {
            upper = "CURRENT_TIMESTAMP".into();
        }
        for precision in 0..=6 {
            if upper == format!("CURRENT_TIMESTAMP('{precision}')") {
                upper = format!("CURRENT_TIMESTAMP({precision})");
                break;
            }
        }
        if upper == "CURRENT_TIMESTAMP"
            || (0..=6).any(|n| upper == format!("CURRENT_TIMESTAMP({n})"))
        {
            return Ok(Some(upper));
        }
        return Err(ConnError::UnsupportedCommand(0));
    }
    if oid == 16 {
        return match text.as_str() {
            "0" | "false" => Ok(Some("false".into())),
            "1" | "true" => Ok(Some("true".into())),
            _ => Err(ConnError::UnsupportedCommand(0)),
        };
    }
    if matches!(oid, 20 | 21 | 23 | 700 | 701 | 1700) {
        if !text.parse::<f64>().is_ok_and(f64::is_finite) {
            return Err(ConnError::UnsupportedCommand(0));
        }
        return Ok(Some(text));
    }
    if oid == 17 {
        return Err(ConnError::UnsupportedCommand(0));
    }
    if oid == 1082 && text.starts_with("0000-") || oid == 1114 && text.starts_with("0000-") {
        return Err(ConnError::UnsupportedCommand(0));
    }
    let name = format_column_type(oid, None)?;
    Ok(Some(format!("'{}'::{name}", text.replace('\'', "''"))))
}

// PostgreSQL nodeToString is an architecture-dependent internal format. This
// bounded codec uses 64-bit little-endian Datum/varlena layout (the supported
// server targets), and only nodes whose semantics we can reconstruct. No SQL
// suffix or function body from a client is ever returned as a definition.
fn default_const_tree(oid: i64, bytes: &[u8], len: i16, byval: bool) -> String {
    let value = bytes
        .iter()
        .map(|b| (*b as i8).to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let size = if byval { len as usize } else { bytes.len() };
    let collid = if matches!(oid, 25 | 1042 | 1043) {
        100
    } else {
        0
    };
    format!(
        "{{CONST :consttype {oid} :consttypmod -1 :constcollid {collid} :constlen {len} :constbyval {byval} :constisnull false :location -1 :constvalue {size} [ {value} ]}}"
    )
}

fn default_varlena(data: &[u8]) -> ConnResult<Vec<u8>> {
    let size = u32::try_from(data.len() + 4).map_err(|_| ConnError::UnsupportedCommand(0))?;
    if size > 0x3fff_ffff {
        return Err(ConnError::UnsupportedCommand(0));
    }
    let mut bytes = (size << 2).to_le_bytes().to_vec();
    bytes.extend_from_slice(data);
    Ok(bytes)
}

fn default_node_tree(
    column: &astersql_meta_model::ColumnInfo,
    oid: i64,
    sql: &str,
) -> ConnResult<String> {
    let unsupported = || ConnError::UnsupportedCommand(0);
    if !cfg!(target_endian = "little") || std::mem::size_of::<usize>() != 8 {
        return Err(unsupported());
    }
    if sql.starts_with("CURRENT_TIMESTAMP") {
        let precision = if sql == "CURRENT_TIMESTAMP" {
            -1
        } else {
            sql.strip_prefix("CURRENT_TIMESTAMP(")
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|n| (0..=6).contains(n))
                .ok_or_else(unsupported)?
        };
        if !matches!(oid, 1114 | 1184) {
            return Err(unsupported());
        }
        let tree = format!(
            "{{SQLVALUEFUNCTION :op {} :type 1184 :typmod {precision} :location -1}}",
            if precision == -1 { 3 } else { 4 }
        );
        return Ok(if oid == 1114 {
            format!(
                "{{FUNCEXPR :funcid 2027 :funcresulttype 1114 :funcretset false :funcvariadic false :funcformat 2 :funccollid 0 :inputcollid 0 :args ({tree}) :location -1}}"
            )
        } else {
            tree
        });
    }
    let (mut bytes, len, byval) = match oid {
        16 => (vec![u8::from(sql == "true")], 1, true),
        21 => (
            sql.parse::<i16>()
                .map_err(|_| unsupported())?
                .to_le_bytes()
                .to_vec(),
            2,
            true,
        ),
        23 => (
            sql.parse::<i32>()
                .map_err(|_| unsupported())?
                .to_le_bytes()
                .to_vec(),
            4,
            true,
        ),
        20 => (
            sql.parse::<i64>()
                .map_err(|_| unsupported())?
                .to_le_bytes()
                .to_vec(),
            8,
            true,
        ),
        700 => (
            sql.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(unsupported)?
                .to_le_bytes()
                .to_vec(),
            4,
            true,
        ),
        701 => (
            sql.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(unsupported)?
                .to_le_bytes()
                .to_vec(),
            8,
            true,
        ),
        1700 => {
            let wire = sql
                .parse::<astersql_types::pg_numeric::PgNumeric>()
                .map_err(|_| unsupported())?
                .to_binary();
            let word = |at| u16::from_be_bytes([wire[at], wire[at + 1]]);
            let mut data = (word(4) | word(6)).to_le_bytes().to_vec();
            data.extend_from_slice(&word(2).to_le_bytes());
            for pair in wire[8..].chunks_exact(2) {
                data.extend_from_slice(&u16::from_be_bytes([pair[0], pair[1]]).to_le_bytes());
            }
            (default_varlena(&data)?, -1, false)
        }
        25 | 1042 | 1043 => {
            let Some(astersql_meta_model::DefaultValue::String(value)) = column.GetDefaultValue()
            else {
                return Err(unsupported());
            };
            let text = std::str::from_utf8(&value).map_err(|_| unsupported())?;
            if text.contains('\0') {
                return Err(unsupported());
            }
            (default_varlena(text.as_bytes())?, -1, false)
        }
        1082 | 1083 | 1114 | 1184 => {
            let Some(astersql_meta_model::DefaultValue::String(value)) = column.GetDefaultValue()
            else {
                return Err(unsupported());
            };
            let text = std::str::from_utf8(&value).map_err(|_| unsupported())?;
            use astersql_types::pg_temporal::{PgDate, PgTime, PgTimestamp, PgTimestampTz};
            let bytes = match oid {
                1082 => i32::from_be_bytes(
                    text.parse::<PgDate>()
                        .map_err(|_| unsupported())?
                        .to_binary(),
                )
                .to_le_bytes()
                .to_vec(),
                1083 => i64::from_be_bytes(
                    text.parse::<PgTime>()
                        .map_err(|_| unsupported())?
                        .to_binary(),
                )
                .to_le_bytes()
                .to_vec(),
                1114 => i64::from_be_bytes(
                    text.parse::<PgTimestamp>()
                        .map_err(|_| unsupported())?
                        .to_binary(),
                )
                .to_le_bytes()
                .to_vec(),
                _ => i64::from_be_bytes(
                    text.parse::<PgTimestampTz>()
                        .map_err(|_| unsupported())?
                        .to_binary(),
                )
                .to_le_bytes()
                .to_vec(),
            };
            (bytes, if oid == 1082 { 4 } else { 8 }, true)
        }
        // These types need their own Datum conversion; never label a SQL
        // fragment or a native datetime's bytes as a PostgreSQL tree.
        _ => return Err(unsupported()),
    };
    if byval {
        bytes.resize(8, 0);
    }
    Ok(default_const_tree(oid, &bytes, len, byval))
}

// The admitted generated-column subset is int4-column + int4-constant.
// Encode actual PG18 nodes; attribute slots, not mutable offsets, identify Vars.
fn generated_node_tree(
    expression: &astersql_meta_model::PostgreSQLCheckExpression,
    table: &astersql_meta_model::TableInfo,
) -> ConnResult<String> {
    use astersql_meta_model::PostgreSQLCheckExpression as B;
    let unsupported = || ConnError::UnsupportedCommand(0);
    let B::Binary(op, left, right) = expression else {
        return Err(unsupported());
    };
    let (B::Column(id), B::Literal(value)) = (left.as_ref(), right.as_ref()) else {
        return Err(unsupported());
    };
    if op != "+" {
        return Err(unsupported());
    }
    let column = table
        .Columns
        .iter()
        .find(|c| {
            c.ID == *id
                && !c.Hidden
                && !c.IsGenerated()
                && c.State == astersql_meta_model::StatePublic
        })
        .ok_or_else(unsupported)?;
    if native_column_type(column)?.0 != 23 {
        return Err(unsupported());
    }
    let slots = table
        .postgresql_attribute_slots()
        .map_err(|_| unsupported())?;
    let attnum = slots
        .iter()
        .position(|(slot, dropped)| slot == id && !dropped)
        .ok_or_else(unsupported)?
        + 1;
    let number = value.parse::<i32>().map_err(|_| unsupported())?;
    let mut bytes = number.to_le_bytes().to_vec();
    bytes.resize(8, 0);
    let constant = default_const_tree(23, &bytes, 4, true);
    Ok(format!(
        "{{OPEXPR :opno 551 :opfuncid 177 :opresulttype 23 :opretset false :opcollid 0 :inputcollid 0 :args ({{VAR :varno 1 :varattno {attnum} :vartype 23 :vartypmod -1 :varcollid 0 :varnullingrels (b) :varlevelsup 0 :varreturningtype 0 :varnosyn 1 :varattnosyn {attnum} :location -1}} {constant}) :location -1}}"
    ))
}

fn deparse_generated_tree(
    tree: &str,
    relation: i64,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
) -> ConnResult<String> {
    let unsupported = || ConnError::UnsupportedCommand(0);
    if relation <= 0 || tree.len() > 1_048_576 {
        return Err(unsupported());
    }
    let tables = snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .map_err(|_| unsupported())?;
    for table in tables {
        let Some(model) = table.model_meta.as_ref() else {
            continue;
        };
        if i64::from(crate::pg_oid::table_oid(model.ID)?) != relation {
            continue;
        }
        for column in &model.Columns {
            if let Some(bound) = &column.PostgreSQLGenerated {
                if generated_node_tree(bound, model)? == tree {
                    return bound
                        .render(model, false, &mut Vec::new())
                        .ok_or_else(unsupported);
                }
            }
        }
    }
    Err(unsupported())
}

fn deparse_default_tree(tree: &str) -> ConnResult<String> {
    let unsupported = || ConnError::UnsupportedCommand(0);
    if tree.len() > 1_048_576
        || !cfg!(target_endian = "little")
        || std::mem::size_of::<usize>() != 8
    {
        return Err(unsupported());
    }
    if let Some(inner) = tree.strip_prefix("{FUNCEXPR :funcid 2027 :funcresulttype 1114 :funcretset false :funcvariadic false :funcformat 2 :funccollid 0 :inputcollid 0 :args (").and_then(|s| s.strip_suffix(") :location -1}")) {
        if !inner.starts_with("{SQLVALUEFUNCTION ") { return Err(unsupported()); }
        return deparse_default_tree(inner);
    }
    if let Some(body) = tree
        .strip_prefix("{SQLVALUEFUNCTION :op ")
        .and_then(|s| s.strip_suffix(" :location -1}"))
    {
        let words: Vec<_> = body.split_whitespace().collect();
        if words.len() != 5 || words[1..4] != [":type", "1184", ":typmod"] {
            return Err(unsupported());
        }
        let precision = words[4].parse::<i32>().map_err(|_| unsupported())?;
        return match (words[0], precision) {
            ("3", -1) => Ok("CURRENT_TIMESTAMP".into()),
            ("4", 0..=6) => Ok(format!("CURRENT_TIMESTAMP({precision})")),
            _ => Err(unsupported()),
        };
    }
    let words: Vec<_> = tree.split_whitespace().collect();
    if words.len() < 22
        || words[0] != "{CONST"
        || words[1] != ":consttype"
        || words[3..6] != [":consttypmod", "-1", ":constcollid"]
        || words[7] != ":constlen"
        || words[9] != ":constbyval"
        || words[11..16] != [":constisnull", "false", ":location", "-1", ":constvalue"]
        || words[17] != "["
        || words[words.len() - 1] != "]}"
    {
        return Err(unsupported());
    }
    let oid = words[2].parse::<i64>().map_err(|_| unsupported())?;
    let len = words[8].parse::<i16>().map_err(|_| unsupported())?;
    let byval = match words[10] {
        "true" => true,
        "false" => false,
        _ => return Err(unsupported()),
    };
    let bytes = words[18..words.len() - 1]
        .iter()
        .map(|s| s.parse::<i8>().map(|b| b as u8).map_err(|_| unsupported()))
        .collect::<ConnResult<Vec<_>>>()?;
    // Canonical reconstruction also rejects unrecognized/trailing fields,
    // incorrect lengths, collation identities and malformed Datum padding.
    if default_const_tree(oid, &bytes, len, byval) != tree {
        return Err(unsupported());
    }
    let expected_len = match oid {
        16 => 1,
        21 => 2,
        23 | 700 | 1082 => 4,
        20 | 701 | 1083 | 1114 | 1184 => 8,
        25 | 1042 | 1043 | 1700 => -1,
        _ => return Err(unsupported()),
    };
    if len != expected_len
        || byval != (len > 0)
        || (byval && (bytes.len() != 8 || bytes[len as usize..].iter().any(|b| *b != 0)))
    {
        return Err(unsupported());
    }
    let text = if byval {
        match oid {
            16 => match bytes[0] {
                0 => "false".into(),
                1 => "true".into(),
                _ => return Err(unsupported()),
            },
            21 => i16::from_le_bytes(bytes[..2].try_into().unwrap()).to_string(),
            23 => i32::from_le_bytes(bytes[..4].try_into().unwrap()).to_string(),
            20 => i64::from_le_bytes(bytes[..8].try_into().unwrap()).to_string(),
            700 => {
                let n = f32::from_le_bytes(bytes[..4].try_into().unwrap());
                if !n.is_finite() {
                    return Err(unsupported());
                }
                n.to_string()
            }
            701 => {
                let n = f64::from_le_bytes(bytes[..8].try_into().unwrap());
                if !n.is_finite() {
                    return Err(unsupported());
                }
                n.to_string()
            }
            1082 | 1083 | 1114 | 1184 => {
                use astersql_types::pg_temporal::{PgDate, PgTime, PgTimestamp, PgTimestampTz};
                let data = if oid == 1082 {
                    i32::from_le_bytes(bytes[..4].try_into().unwrap())
                        .to_be_bytes()
                        .to_vec()
                } else {
                    i64::from_le_bytes(bytes[..8].try_into().unwrap())
                        .to_be_bytes()
                        .to_vec()
                };
                let value = match oid {
                    1082 => PgDate::from_binary(&data)
                        .map_err(|_| unsupported())?
                        .to_string(),
                    1083 => PgTime::from_binary(&data)
                        .map_err(|_| unsupported())?
                        .to_string(),
                    1114 => PgTimestamp::from_binary(&data)
                        .map_err(|_| unsupported())?
                        .to_string(),
                    _ => PgTimestampTz::from_binary(&data)
                        .map_err(|_| unsupported())?
                        .to_string(),
                };
                format!(
                    "'{}'::{}",
                    value.replace('\'', "''"),
                    format_column_type(oid, None)?
                )
            }
            _ => return Err(unsupported()),
        }
    } else {
        if bytes.len() < 4
            || u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize != bytes.len() << 2
        {
            return Err(unsupported());
        }
        let data = &bytes[4..];
        if oid == 1700 {
            if data.len() < 2 || data.len() % 2 != 0 {
                return Err(unsupported());
            }
            let header = u16::from_le_bytes(data[..2].try_into().unwrap());
            let (sign, scale, weight, offset) = if header & 0xc000 == 0x8000 {
                (
                    if header & 0x2000 != 0 { 0x4000u16 } else { 0 },
                    (header >> 7) & 0x3f,
                    ((header & 0x3f) as i16) - if header & 0x40 != 0 { 64 } else { 0 },
                    2,
                )
            } else {
                if data.len() < 4 || header & 0xc000 >= 0x8000 {
                    return Err(unsupported());
                }
                (
                    header & 0x4000,
                    header & 0x3fff,
                    i16::from_le_bytes(data[2..4].try_into().unwrap()),
                    4,
                )
            };
            let mut wire = (((data.len() - offset) / 2) as u16).to_be_bytes().to_vec();
            wire.extend_from_slice(&weight.to_be_bytes());
            wire.extend_from_slice(&sign.to_be_bytes());
            wire.extend_from_slice(&scale.to_be_bytes());
            for pair in data[offset..].chunks_exact(2) {
                wire.extend_from_slice(&u16::from_le_bytes([pair[0], pair[1]]).to_be_bytes());
            }
            astersql_types::pg_numeric::PgNumeric::from_binary(&wire)
                .map_err(|_| unsupported())?
                .to_string()
        } else {
            let text = std::str::from_utf8(data).map_err(|_| unsupported())?;
            if text.contains('\0') {
                return Err(unsupported());
            }
            let literal = if text.contains('\\') {
                format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
            } else {
                format!("'{}'", text.replace('\'', "''"))
            };
            // Bare CHARACTER means character(1) in SQL. bpchar retains the
            // unconstrained internal type, so cloning never truncates to one.
            let name = if oid == 1042 {
                "bpchar".into()
            } else {
                format_column_type(oid, None)?
            };
            format!("{literal}::{name}")
        }
    };
    Ok(text)
}

fn standard_domain_types(
    standard: &astersql_session::runtime::PgStandardSchema,
) -> [(i64, &'static str, i64); 4] {
    [
        (standard.sql_identifier, "sql_identifier", 19),
        (standard.character_data, "character_data", 1043),
        (standard.yes_or_no, "yes_or_no", 1043),
        (standard.cardinal_number, "cardinal_number", 23),
    ]
}

fn builtin_collation(oid: i64) -> i64 {
    match oid {
        19 => 950,
        25 | 1042 | 1043 | 1003 | 1009 | 1014 | 1015 => 100,
        _ => 0,
    }
}

pub(crate) fn column_catalog_rows(
    relation: &str,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
) -> ConnResult<Vec<Vec<Value>>> {
    check_catalog_cancel(cancel)?;
    if relation == "pg_type" {
        // Builtins are independent of user relations, including malformed native
        // models. User types remain gated at DDL until they have durable identities.
        return Ok(COLUMN_TYPES
            .iter()
            .map(|t| {
                vec![
                    Value::Signed(t.oid),
                    Value::Text(t.name.into()),
                    Value::Signed(11),
                    Value::Text(t.kind.into()),
                    Value::Text(t.category.into()),
                    Value::Signed(0),
                    Value::Signed(0),
                    Value::Signed(-1),
                    Value::Signed(0),
                    Value::Null,
                    Value::Text("false".into()),
                    Value::Null,
                    Value::Signed(t.element),
                    Value::Text("true".into()),
                    Value::Null,
                    Value::Null,
                    Value::Signed(t.array),
                    Value::Text(",".into()),
                    Value::Signed(t.length),
                    Value::Text(t.by_value.to_string()),
                    Value::Null, // range subtype
                    Value::Signed(builtin_collation(t.oid)),
                    Value::Signed(t.input),
                ]
            })
            .collect());
    }
    let mut rows = Vec::new();
    let mut default_ids = std::collections::HashSet::new();
    let Some(schema) = snapshot
        .AllSchemas()
        .into_iter()
        .find(|s| s.name.lower == database.to_lowercase())
    else {
        return Ok(rows);
    };
    for table in snapshot
        .SchemaTableInfos(&schema.name)
        .map_err(|e| ConnError::Session(e.to_string()))?
    {
        check_catalog_cancel(cancel)?;
        let model = table.model_meta.as_ref().ok_or_else(|| {
            ConnError::Session(format!(
                "PG column catalog requires complete ModelMeta for {}",
                table.name.original
            ))
        })?;
        if model.State != astersql_meta_model::StatePublic || model.Sequence.is_some() {
            continue;
        }
        let relid = i64::from(crate::pg_oid::table_oid(model.ID)?);
        let slots = model
            .postgresql_attribute_slots()
            .map_err(|_| ConnError::UnsupportedCommand(0))?;
        for (index, (id, dropped)) in slots.iter().enumerate() {
            check_catalog_cancel(cancel)?;
            let position = (index + 1) as i64;
            if *dropped {
                if relation == "pg_attribute" {
                    rows.push(vec![
                        Value::Signed(relid),
                        Value::Signed(position),
                        Value::Text(format!("........pg.dropped.{position}........")),
                        Value::Signed(0),
                        Value::Signed(-1),
                        Value::Signed(0),
                        Value::Text("false".into()),
                        Value::Text("true".into()),
                        Value::Text("true".into()),
                        Value::Text(String::new()),
                        Value::Text(String::new()),
                        Value::Null,
                        Value::Text("false".into()),
                        Value::Null,
                        Value::Null,
                        Value::Signed(0),
                    ]);
                    if rows.len() > MAX_CATALOG_ROWS {
                        return Err(catalog_row_limit());
                    }
                }
                continue;
            }
            let column = model
                .Columns
                .iter()
                .find(|c| c.ID == *id)
                .ok_or(ConnError::UnsupportedCommand(0))?;
            if column.State != astersql_meta_model::StatePublic {
                continue;
            }
            let (oid, modifier) = native_column_type(column)?;
            let generated = column.PostgreSQLGenerated.as_ref();
            if generated.is_some() && (!column.IsGenerated() || oid != 23) {
                return Err(ConnError::UnsupportedCommand(0));
            }
            let generated_tree = if let Some(bound) = generated {
                if bound.render(&model, true, &mut Vec::new()).as_deref()
                    != Some(column.GeneratedExprString.as_str())
                {
                    return Err(ConnError::UnsupportedCommand(0));
                }
                Some(generated_node_tree(bound, &model)?)
            } else {
                None
            };
            let default = if generated.is_some() {
                None
            } else {
                column_default(column, oid)?
            };
            let has_definition = generated.is_some() || default.is_some();
            if column.PostgreSQLHasDefault.is_some_and(|exists| {
                exists != has_definition || exists != column.PostgreSQLDefaultID.is_some()
            }) || column.PostgreSQLDefaultID.is_some_and(|id| id <= 0)
            {
                return Err(ConnError::UnsupportedCommand(0));
            }
            if let Some(id) = column.PostgreSQLDefaultID {
                if !default_ids.insert(id) {
                    return Err(ConnError::UnsupportedCommand(0));
                }
            }
            if relation == "pg_attrdef" {
                if has_definition {
                    // Bind the typed value to an actual PostgreSQL node, without
                    // evaluating runtime functions during catalog reads.
                    rows.push(vec![
                        Value::Signed(relid),
                        Value::Signed(position),
                        Value::Text(if let Some(tree) = &generated_tree {
                            tree.clone()
                        } else {
                            default_node_tree(
                                column,
                                oid,
                                default.as_ref().ok_or(ConnError::UnsupportedCommand(0))?,
                            )?
                        }),
                        Value::Signed(i64::from(crate::pg_oid::namespace_oid(
                            column
                                .PostgreSQLDefaultID
                                .ok_or(ConnError::UnsupportedCommand(0))?,
                        )?)),
                    ]);
                }
            } else {
                rows.push(vec![
                    Value::Signed(relid),
                    Value::Signed(position),
                    Value::Text(column.Name.O.clone()),
                    Value::Signed(oid),
                    Value::Signed(modifier),
                    Value::Signed(0),
                    Value::Text(
                        astersql_parser_mysql::r#type::HasNotNullFlag(column.GetFlag()).to_string(),
                    ),
                    Value::Text("false".into()),
                    Value::Text("true".into()),
                    // Only explicit durable identity metadata supplies this attribute.
                    Value::Text(
                        column
                            .PostgreSQLIdentity
                            .as_ref()
                            .map(|i| if i.Always { "a" } else { "d" })
                            .unwrap_or("")
                            .into(),
                    ),
                    Value::Text(
                        if column.PostgreSQLGenerated.is_some() {
                            if column.GeneratedStored { "s" } else { "v" }
                        } else {
                            ""
                        }
                        .into(),
                    ),
                    Value::Null,
                    Value::Text(
                        column
                            .PostgreSQLHasDefault
                            .unwrap_or(has_definition)
                            .to_string(),
                    ),
                    catalog_row_xmin(model, &format!("a:{}", column.ID)),
                    Value::Null, // ACL is resolved against the session actor
                    if builtin_collation(oid) == 0 || model.PostgreSQLNumericText {
                        Value::Signed(builtin_collation(oid))
                    } else {
                        Value::Null
                    },
                ]);
            }
            if rows.len() > MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
        }
    }
    Ok(rows)
}

// Quote all native names, including PostgreSQL keywords and embedded quotes.
fn pg_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_ordinary_catalog_index(index: &astersql_meta_model::IndexInfo) -> bool {
    index.Tp == astersql_meta_model::ast::IndexType::Btree
        && !index.Invisible
        && !index.Global
        && !index.Columns.is_empty()
        && index.Columns.len() <= i16::MAX as usize
        && !index.MVIndex
        && index.VectorInfo.is_none()
        && index.InvertedInfo.is_none()
        && index.FullTextInfo.is_none()
        && index.ConditionExprString.is_empty()
        && index
            .Columns
            .iter()
            .all(|column| column.Length == -1 && !column.UseChangingType)
}

// Native integer handles have a real primary key but no secondary IndexInfo.
// Reserve the negative local ID -1 for that projection; ordinary IDs are positive.
pub(crate) fn catalog_indexes(
    model: &astersql_meta_model::TableInfo,
) -> ConnResult<Vec<astersql_meta_model::IndexInfo>> {
    if model.Indices.iter().any(|i| i.ID <= 0) {
        return Err(ConnError::UnsupportedCommand(0));
    }
    let mut ids = std::collections::HashSet::new();
    if model.Indices.iter().any(|i| !ids.insert(i.ID))
        || model.Indices.iter().filter(|i| i.Primary).count() > 1
    {
        return Err(ConnError::UnsupportedCommand(0));
    }
    let mut indexes = model.Indices.clone();
    // A named PG declaration is a schema relation name, unlike native PRIMARY.
    for index in indexes.iter_mut().filter(|i| i.Primary) {
        if let Some(name) = &index.PostgreSQLConstraintName {
            index.Name = astersql_parser_ast::NewCIStr(name);
        }
    }
    if model.PKIsHandle && !indexes.iter().any(|i| i.Primary) {
        let columns: Vec<_> = model
            .Columns
            .iter()
            .filter(|c| {
                c.State == astersql_meta_model::StatePublic
                    && !c.Hidden
                    && astersql_parser_mysql::r#type::HasPriKeyFlag(c.GetFlag())
            })
            .collect();
        let [column] = columns.as_slice() else {
            return Err(ConnError::UnsupportedCommand(0));
        };
        if !matches!(
            column.GetType(),
            astersql_parser_mysql::r#type::TypeTiny
                | astersql_parser_mysql::r#type::TypeShort
                | astersql_parser_mysql::r#type::TypeInt24
                | astersql_parser_mysql::r#type::TypeLong
                | astersql_parser_mysql::r#type::TypeLonglong
        ) {
            return Err(ConnError::UnsupportedCommand(0));
        }
        indexes.push(astersql_meta_model::IndexInfo {
            ID: -1,
            // The primary handle is the row storage itself, not a secondary
            // index awaiting a backfill job.
            PostgreSQLBuildComplete: true,
            Name: astersql_parser_ast::NewCIStr(
                model
                    .PostgreSQLPrimaryConstraint
                    .as_deref()
                    .unwrap_or("PRIMARY"),
            ),
            PostgreSQLConstraintName: model.PostgreSQLPrimaryConstraint.clone(),
            Columns: vec![astersql_meta_model::IndexColumn {
                Name: column.Name.clone(),
                Offset: column.Offset,
                Length: -1,
                ..Default::default()
            }],
            Tp: astersql_meta_model::ast::IndexType::Btree,
            Unique: true,
            Primary: true,
            State: astersql_meta_model::StatePublic,
            ..Default::default()
        });
    }
    crate::pg_oid::table_oid(model.ID).map_err(|_| ConnError::UnsupportedCommand(0))?;
    for index in &indexes {
        crate::pg_oid::index_oid(model.ID, index.ID)
            .map_err(|_| ConnError::UnsupportedCommand(0))?;
    }
    Ok(indexes)
}

// Verified against PostgreSQL 18.4 and 18.6. Registration and actual key
// association share this source; varchar is binary-compatible with text, not a
// separate varchar opclass. Family members (pg_amop/pg_amproc) remain unavailable.
struct BtreeOpclass {
    oid: i64,
    name: &'static str,
    input: i64,
    family: i64,
    family_name: &'static str,
}
const BTREE_OPCLASSES: &[BtreeOpclass] = &[
    BtreeOpclass {
        oid: 1979,
        name: "int2_ops",
        input: 21,
        family: 1976,
        family_name: "integer_ops",
    },
    BtreeOpclass {
        oid: 1978,
        name: "int4_ops",
        input: 23,
        family: 1976,
        family_name: "integer_ops",
    },
    BtreeOpclass {
        oid: 3124,
        name: "int8_ops",
        input: 20,
        family: 1976,
        family_name: "integer_ops",
    },
    BtreeOpclass {
        oid: 3126,
        name: "text_ops",
        input: 25,
        family: 1994,
        family_name: "text_ops",
    },
];

// The column's durable declaration must certify the comparator used by both
// runtime_value_to_datum and the actual index encoder; database locale alone
// cannot establish that an old/native varchar index has C comparison semantics.
fn btree_key_registration(column: &astersql_meta_model::ColumnInfo) -> Option<(i64, i64)> {
    if astersql_parser_mysql::r#type::HasUnsignedFlag(column.GetFlag()) {
        return None;
    }
    let oid = native_column_type(column).ok()?.0;
    let (input, collation) = match oid {
        21 | 23 | 20 => (oid, 0),
        1043 if column.FieldType.IsPostgreSQLDeclaration()
            && column.FieldType.PostgreSQLTextOid() == Some(1043)
            && column.GetCollate() == "utf8mb4_0900_bin" =>
        {
            (25, 100)
        }
        _ => return None,
    };
    BTREE_OPCLASSES
        .iter()
        .find(|class| class.input == input)
        .map(|class| (class.oid, collation))
}
// Read the version from the same immutable model that supplies object identity.
// An absent/invalid certificate remains unknown, never a synthesized transaction.
fn catalog_row_xmin(model: &astersql_meta_model::TableInfo, key: &str) -> Value {
    model
        .PostgreSQLCatalogRowVersions
        .get(key)
        .filter(|(generation, xid)| *generation > 0 && *xid >= 3)
        .map_or(Value::Null, |(_, xid)| Value::Signed(i64::from(*xid)))
}

// A certificate is written only by synchronous PG CREATE TABLE after rejecting
// deferred/NOT VALID/partition forms, before publishing its empty storage. Native
// legacy models and subsequently introduced identities have no certificate.
fn constraint_state_row(
    row: &mut [Value],
    model: &astersql_meta_model::TableInfo,
    key: &str,
    enforced: bool,
) {
    row[16] = catalog_row_xmin(model, &format!("c:{key}"));
    if model.Partition.is_some() {
        return;
    }
    let Some(validated) = model.PostgreSQLImmediateConstraintValidation.get(key) else {
        return;
    };
    if *validated != enforced {
        return;
    }
    for (slot, value) in [
        (11, false),
        (12, false),
        (13, key.starts_with("i:") || key.starts_with("f:")),
        (23, *validated),
        (24, enforced),
        (25, true),
        (29, false),
    ] {
        row[slot] = Value::Text(value.to_string());
    }
    for slot in [26, 27, 28] {
        row[slot] = Value::Signed(0);
    }
}

pub(crate) fn index_constraint_rows(
    relation: &str,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
    namespaces: &[astersql_session::runtime::PgNamespaceFact],
) -> ConnResult<Vec<Vec<Value>>> {
    index_constraint_rows_with_local(relation, snapshot, database, cancel, namespaces, Vec::new())
}
fn index_constraint_rows_with_local(
    relation: &str,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
    namespaces: &[astersql_session::runtime::PgNamespaceFact],
    local: Vec<astersql_meta_model::TableInfo>,
) -> ConnResult<Vec<Vec<Value>>> {
    use astersql_meta_model::StatePublic;
    check_catalog_cancel(cancel)?;
    let Some(schema) = snapshot
        .AllSchemas()
        .into_iter()
        .find(|s| s.name.lower == database.to_lowercase())
    else {
        return Ok(Vec::new());
    };
    let mut tables = snapshot
        .SchemaTableInfos(&schema.name)
        .map_err(|e| ConnError::Session(e.to_string()))?;
    tables.extend(
        local
            .into_iter()
            .map(|model| astersql_infoschema::Table::from_model(model).0),
    );
    let namespace = i64::from(crate::pg_oid::namespace_oid(schema.id)?);
    let mut rows = Vec::new();
    let unsupported = || ConnError::UnsupportedCommand(0);
    let key_columns = |model: &astersql_meta_model::TableInfo,
                       names: &[String]|
     -> ConnResult<Vec<(i64, String)>> {
        names
            .iter()
            .map(|name| {
                let column = model
                    .Columns
                    .iter()
                    .find(|c| c.State == StatePublic && !c.Hidden && c.Name.O == *name)
                    .ok_or_else(unsupported)?;
                let position = model
                    .postgresql_attribute_number(column.ID)
                    .map_err(|_| unsupported())?;
                Ok((position as i64, pg_identifier(&column.Name.O)))
            })
            .collect()
    };
    let array = |columns: &[(i64, String)]| {
        Value::Text(format!(
            "{{{}}}",
            columns
                .iter()
                .map(|c| c.0.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ))
    };
    let names = |columns: &[(i64, String)]| {
        columns
            .iter()
            .map(|c| c.1.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let action = |value: i32| -> ConnResult<(&str, &str)> {
        Ok(match value {
            0 | 4 => ("a", "NO ACTION"),
            1 => ("r", "RESTRICT"),
            2 => ("c", "CASCADE"),
            3 => ("n", "SET NULL"),
            5 => ("d", "SET DEFAULT"),
            _ => return Err(unsupported()),
        })
    };
    for table in &tables {
        check_catalog_cancel(cancel)?;
        let model = table.model_meta.as_ref().ok_or_else(unsupported)?;
        let namespace = model
            .PostgreSQLNamespace
            .as_ref()
            .map_or(Ok(namespace), |(id, _)| namespace_oid(*id))?;
        if model.State != StatePublic || model.Sequence.is_some() || model.View.is_some() {
            continue;
        }
        let relid = i64::from(crate::pg_oid::table_oid(model.ID)?);
        let indexes = catalog_indexes(model)?;
        // Legacy native UNIQUE metadata does not distinguish a declaration from
        // CREATE UNIQUE INDEX. Refuse that ambiguous projection; PG-origin
        // standalone indexes have explicit dialect provenance and no owner.
        if relation == "pg_constraint"
            && indexes.iter().any(|i| {
                i.State == StatePublic
                    && i.Unique
                    && !i.Primary
                    && !model.ExactName
                    && i.PostgreSQLConstraintName.is_none()
            })
        {
            return Err(unsupported());
        }
        if matches!(relation, "pg_index" | "pg_indexes")
            && indexes.iter().any(|i| i.State != StatePublic)
        {
            // The PG adapter has no concurrent-index state machine. A native
            // transitional index is unavailable, not an absent successful row.
            return Err(unsupported());
        }
        for index in indexes.iter().filter(|i| i.State == StatePublic) {
            if !is_ordinary_catalog_index(index) {
                return Err(unsupported());
            }
            let columns = key_columns(
                model,
                &index
                    .Columns
                    .iter()
                    .map(|c| c.Name.O.clone())
                    .collect::<Vec<_>>(),
            )?;
            // Native index offsets still address the compact native row layout;
            // validate them against that layout, never against persistent attnum.
            if index.Columns.iter().any(|key| {
                !model
                    .Columns
                    .iter()
                    .any(|column| column.Name.O == key.Name.O && column.Offset == key.Offset)
            }) {
                return Err(unsupported());
            }
            let oid = i64::from(crate::pg_oid::index_oid(model.ID, index.ID)?);
            let (schema_name, table_name) = match &model.PostgreSQLNamespace {
                Some((id, name)) => (
                    namespaces
                        .iter()
                        .find(|fact| fact.id == *id)
                        .map(|fact| fact.name.as_str())
                        .ok_or_else(unsupported)?,
                    name.as_str(),
                ),
                None => ("public", model.Name.O.as_str()),
            };
            let definition = format!(
                "CREATE {}INDEX {} ON {}.{} USING btree ({})",
                if index.Unique { "UNIQUE " } else { "" },
                pg_identifier(&index.Name.O),
                if schema_name == "public" {
                    "public".into()
                } else {
                    pg_identifier(schema_name)
                },
                pg_identifier(table_name),
                names(&columns)
            );
            if matches!(relation, "pg_index" | "pg_indexes")
                && index.BackfillState != astersql_meta_model::BackfillStateInapplicable
            {
                return Err(unsupported());
            }
            let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
            if relation == "pg_indexes" {
                // Like pg_class.reltablespace, the shared model has no explicit
                // PostgreSQL tablespace assignment. The view's LEFT JOIN yields NULL.
                row[0] = Value::Text(schema_name.into());
                row[1] = Value::Text(table_name.into());
                row[2] = Value::Text(index.Name.O.clone());
                row[4] = Value::Text(definition);
            } else if relation == "pg_index" {
                row[0] = Value::Signed(oid);
                row[1] = Value::Signed(relid);
                row[2] = Value::Signed(columns.len() as i64);
                row[3] = row[2].clone();
                row[4] = Value::Text(index.Unique.to_string());
                row[5] = Value::Text(index.Primary.to_string());
                row[6] = Value::Text("false".into());
                row[7] = Value::Text(
                    columns
                        .iter()
                        .map(|c| c.0.to_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                );
                // Only ordinary native keys reach this provider. PG declarations
                // with direction/NULL ordering or INCLUDE are rejected before DDL
                // because the native model cannot preserve those facts.
                row[8] = Value::Text(vec!["0"; columns.len()].join(" "));
                let registrations: Option<Vec<_>> = index
                    .Columns
                    .iter()
                    .map(|key| {
                        let column = model
                            .Columns
                            .iter()
                            .find(|column| column.Name.O == key.Name.O)?;
                        btree_key_registration(column)
                    })
                    .collect();
                if let Some(registrations) = registrations {
                    row[9] = Value::Text(
                        registrations
                            .iter()
                            .map(|(class, _)| class.to_string())
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                    row[10] = Value::Text(
                        registrations
                            .iter()
                            .map(|(_, collation)| collation.to_string())
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                }
                // Only synchronous ordinary indexes are exposed. EXCLUDE,
                // deferred constraints, CLUSTER, concurrent rebuilds and replica
                // identity DDL are rejected by the PG entry before mutation.
                for (slot, value) in [
                    (13, true),
                    (14, true),
                    (15, false),
                    (16, true),
                    (17, false),
                    (18, false),
                    (19, true),
                    (20, false),
                ] {
                    if index.PostgreSQLBuildComplete {
                        row[slot] = Value::Text(value.to_string());
                    }
                }
                row[21] = Value::Text(definition);
                row[22] = Value::Text(
                    columns
                        .iter()
                        .map(|c| c.1.clone())
                        .collect::<Vec<_>>()
                        .join("\0"),
                );
            } else if index.Primary || (index.Unique && index.PostgreSQLConstraintName.is_some()) {
                row[0] = Value::Signed(oid);
                row[1] = Value::Text(
                    index
                        .PostgreSQLConstraintName
                        .as_ref()
                        .unwrap_or(&index.Name.O)
                        .clone(),
                );
                row[2] = Value::Text(if index.Primary { "p" } else { "u" }.into());
                row[3] = Value::Signed(relid);
                row[4] = Value::Signed(namespace);
                row[5] = array(&columns);
                row[6] = Value::Signed(oid);
                row[7] = Value::Signed(0);
                row[9] = Value::Text(" ".into());
                row[10] = Value::Text(" ".into());
                row[22] = Value::Text(" ".into());
                constraint_state_row(&mut row, model, &format!("i:{}", index.ID), true);
                row[21] = Value::Text(format!(
                    "{} ({})",
                    if index.Primary {
                        "PRIMARY KEY"
                    } else {
                        "UNIQUE"
                    },
                    names(&columns)
                ));
            } else {
                continue;
            }
            rows.push(row);
            if rows.len() > MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
        }
        if relation != "pg_constraint" {
            continue;
        }
        for constraint in model.Constraints.iter().filter(|c| c.State == StatePublic) {
            let bound = model
                .PostgreSQLChecks
                .get(&constraint.ID)
                .ok_or_else(unsupported)?;
            let mut dependencies = Vec::new();
            let expression = bound
                .render(model, false, &mut dependencies)
                .ok_or_else(unsupported)?;
            let columns = key_columns(
                model,
                &dependencies
                    .iter()
                    .map(|id| {
                        model
                            .Columns
                            .iter()
                            .find(|c| c.ID == *id)
                            .unwrap()
                            .Name
                            .O
                            .clone()
                    })
                    .collect::<Vec<_>>(),
            )?;
            if constraint.ID <= 0 {
                return Err(unsupported());
            }
            // Negative odd IDs below -1 are separate from FK's even IDs and
            // the handle primary key. CHECK and NOT NULL occupy distinct residues.
            let local_id = constraint
                .ID
                .checked_mul(-4)
                .and_then(|id| id.checked_sub(1))
                .ok_or_else(unsupported)?;
            let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
            row[0] = Value::Signed(i64::from(crate::pg_oid::index_oid(model.ID, local_id)?));
            row[1] = Value::Text(constraint.Name.O.clone());
            row[2] = Value::Text("c".into());
            row[3] = Value::Signed(relid);
            row[4] = Value::Signed(namespace);
            if !columns.is_empty() {
                row[5] = array(&columns);
            }
            for slot in [6, 7] {
                row[slot] = Value::Signed(0);
            }
            for slot in [9, 10, 22] {
                row[slot] = Value::Text(" ".into());
            }
            constraint_state_row(
                &mut row,
                model,
                &format!("c:{}", constraint.ID),
                constraint.Enforced,
            );
            row[21] = Value::Text(format!(
                "CHECK {}{}",
                expression,
                if constraint.Enforced {
                    ""
                } else {
                    " NOT ENFORCED"
                }
            ));
            rows.push(row);
            if rows.len() > MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
        }
        for column in model.Columns.iter().filter(|c| {
            c.State == StatePublic
                && !c.Hidden
                && astersql_parser_mysql::r#type::HasNotNullFlag(c.GetFlag())
        }) {
            let Some((generation, name)) = &column.PostgreSQLNotNull else {
                // Legacy native nullability has no PG18 constraint identity.
                if model.ExactName {
                    return Err(unsupported());
                }
                continue;
            };
            if column.ID <= 0 || *generation <= 0 {
                return Err(unsupported());
            }
            let a = i128::from(column.ID);
            let b = i128::from(*generation);
            let sum = a.checked_add(b).ok_or_else(unsupported)?;
            let paired = sum
                .checked_mul(sum.checked_add(1).ok_or_else(unsupported)?)
                .and_then(|v| (v / 2).checked_add(b))
                .ok_or_else(unsupported)?;
            let local_id = i64::try_from(paired)
                .ok()
                .and_then(|v| v.checked_mul(-4))
                .and_then(|v| v.checked_sub(3))
                .ok_or_else(unsupported)?;
            let columns = key_columns(model, &[column.Name.O.clone()])?;
            let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
            row[0] = Value::Signed(i64::from(crate::pg_oid::index_oid(model.ID, local_id)?));
            row[1] = Value::Text(name.clone());
            row[2] = Value::Text("n".into());
            row[3] = Value::Signed(relid);
            row[4] = Value::Signed(namespace);
            row[5] = array(&columns);
            for slot in [6, 7] {
                row[slot] = Value::Signed(0);
            }
            for slot in [9, 10, 22] {
                row[slot] = Value::Text(" ".into());
            }
            constraint_state_row(
                &mut row,
                model,
                &format!("n:{}:{generation}", column.ID),
                true,
            );
            row[21] = Value::Text(format!("NOT NULL {}", names(&columns)));
            rows.push(row);
            if rows.len() > MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
        }
        for fk in model.ForeignKeys.iter().filter(|f| f.State == StatePublic) {
            if fk.ID <= 0
                || fk.Cols.is_empty()
                || fk.Cols.len() != fk.RefCols.len()
                || fk.RefSchema.L != schema.name.lower
            {
                return Err(unsupported());
            }
            let parent = tables
                .iter()
                .find(|t| t.name.lower == fk.RefTable.L)
                .and_then(|t| t.model_meta.as_ref())
                .ok_or_else(unsupported)?;
            let columns = key_columns(
                model,
                &fk.Cols.iter().map(|c| c.O.clone()).collect::<Vec<_>>(),
            )?;
            let referenced = key_columns(
                parent,
                &fk.RefCols.iter().map(|c| c.O.clone()).collect::<Vec<_>>(),
            )?;
            if parent.State != StatePublic
                || matches!(fk.OnUpdate, 3 | 5)
                || fk.OnDelete == 5
                || fk
                    .RefCols
                    .iter()
                    .enumerate()
                    .any(|(n, c)| fk.RefCols[..n].iter().any(|p| p.L == c.L))
                || fk
                    .Cols
                    .iter()
                    .enumerate()
                    .any(|(n, c)| fk.Cols[..n].iter().any(|p| p.L == c.L))
            {
                return Err(unsupported());
            }
            let parent_indexes = catalog_indexes(parent)?;
            let referenced_index = parent_indexes
                .iter()
                .find(|i| {
                    i.State == StatePublic
                        && i.Unique
                        && i.Columns.len() == referenced.len()
                        && i.ConditionExprString.is_empty()
                        && fk
                            .RefCols
                            .iter()
                            .all(|r| i.Columns.iter().filter(|c| c.Name.L == r.L).count() == 1)
                        && i.Columns.iter().all(|c| {
                            c.Length == -1
                                && !c.UseChangingType
                                && fk.RefCols.iter().any(|r| c.Name.L == r.L)
                                && parent
                                    .Columns
                                    .iter()
                                    .any(|p| p.Name.L == c.Name.L && p.Offset == c.Offset)
                        })
                })
                .ok_or_else(unsupported)?;
            let (update, update_sql) = action(fk.OnUpdate)?;
            let (delete, delete_sql) = action(fk.OnDelete)?;
            // Negative even IDs are disjoint from native index constraints and
            // the handle primary key (-1), retaining table-local FK identity.
            let local_id = fk.ID.checked_mul(-2).ok_or_else(unsupported)?;
            let mut row = vec![Value::Null; CATALOG_ROW_WIDTH];
            row[0] = Value::Signed(i64::from(crate::pg_oid::index_oid(model.ID, local_id)?));
            row[1] = Value::Text(fk.Name.O.clone());
            row[2] = Value::Text("f".into());
            row[3] = Value::Signed(relid);
            row[4] = Value::Signed(namespace);
            row[5] = array(&columns);
            row[6] = Value::Signed(i64::from(crate::pg_oid::index_oid(
                parent.ID,
                referenced_index.ID,
            )?));
            row[7] = Value::Signed(i64::from(crate::pg_oid::table_oid(parent.ID)?));
            row[8] = array(&referenced);
            row[9] = Value::Text(update.into());
            row[10] = Value::Text(delete.into());
            // Shared FK checks exempt any tuple containing NULL; PostgreSQL
            // FULL/PARTIAL are rejected before DDL, so this is SIMPLE semantics.
            row[22] = Value::Text("s".into());
            constraint_state_row(&mut row, model, &format!("f:{}", fk.ID), true);
            let operators: Option<Vec<_>> = fk
                .RefCols
                .iter()
                .zip(&fk.Cols)
                .map(|(p, c)| {
                    let p = parent.Columns.iter().find(|v| v.Name.L == p.L)?;
                    let c = model.Columns.iter().find(|v| v.Name.L == c.L)?;
                    let pt = native_column_type(p).ok()?.0;
                    let ct = native_column_type(c).ok()?.0;
                    if pt != ct
                        || astersql_parser_mysql::r#type::HasUnsignedFlag(p.GetFlag())
                        || astersql_parser_mysql::r#type::HasUnsignedFlag(c.GetFlag())
                    {
                        return None;
                    }
                    match pt {
                        21 => Some("94"),
                        23 => Some("96"),
                        20 => Some("410"),
                        _ => None,
                    }
                })
                .collect();
            if let Some(operators) = operators {
                for slot in [31, 32, 33] {
                    row[slot] = Value::Text(format!("{{{}}}", operators.join(",")));
                }
            }
            row[21] = Value::Text(format!(
                "FOREIGN KEY ({}) REFERENCES public.{} ({}) ON UPDATE {} ON DELETE {}",
                names(&columns),
                pg_identifier(&parent.Name.O),
                names(&referenced),
                update_sql,
                delete_sql
            ));
            rows.push(row);
            if rows.len() > MAX_CATALOG_ROWS {
                return Err(catalog_row_limit());
            }
        }
    }
    Ok(rows)
}

/// Current-database namespace identities, shared by pg_namespace and path binding.
/// Native databases remain separate PG databases, never search-path schemas.
fn namespace_rows(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
) -> ConnResult<Vec<Vec<Value>>> {
    let mut rows = vec![namespace_row(11, "pg_catalog")];
    if let Some(schema) = snapshot.SchemaByName(&astersql_infoschema::CiString::new(database)) {
        rows.push(namespace_row(namespace_oid(schema.id)?, "public"));
    }
    Ok(rows)
}
pub(crate) fn namespace_names(context: &dyn TiDBContext) -> ConnResult<Vec<String>> {
    let current = context.execute_query("SELECT DATABASE()", false, &CancellationToken::new())?;
    let database = current
        .first()
        .and_then(|r| r.rows.first())
        .and_then(|r| r.first());
    let database = match database {
        Some(Value::Text(name)) => name.as_str(),
        _ => "",
    };
    let snapshot = context
        .schema_snapshot()
        .ok_or_else(|| ConnError::Session("schema snapshot is unavailable".into()))?;
    Ok(namespace_rows_for_context(
        context,
        snapshot.as_ref(),
        database,
        &CancellationToken::new(),
    )?
    .into_iter()
    .filter_map(|row| match row.into_iter().nth(1) {
        Some(Value::Text(name)) => Some(name),
        _ => None,
    })
    .collect())
}

fn namespace_rows_for_context(
    context: &dyn TiDBContext,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    cancel: &CancellationToken,
) -> ConnResult<Vec<Vec<Value>>> {
    check_catalog_cancel(cancel)?;
    if let Some(facts) = context.pg_namespace_facts() {
        return facts?
            .into_iter()
            .map(|fact| {
                check_catalog_cancel(cancel)?;
                let mut row = namespace_row(
                    if fact.name == "pg_catalog" {
                        11
                    } else {
                        namespace_oid(fact.id)?
                    },
                    &fact.name,
                );
                row[5] = fact.owner.map_or(Value::Null, Value::Signed);
                row[6] = fact.acl.map_or(Value::Null, Value::Text);
                row[8] = fact
                    .xid
                    .map_or(Value::Null, |xid| Value::Signed(i64::from(xid)));
                // Internal source marker, never exposed as a catalog attribute.
                row[7] = Value::Signed(i64::from(fact.acl_available));
                Ok(row)
            })
            .collect();
    }
    namespace_rows(snapshot, database)
}

// An identity's durable SequenceID links it to the declared owning column.
// Independent sequences need their own creation provenance, never range inference.
fn sequence_declared_type(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    sequence: &astersql_meta_model::TableInfo,
) -> ConnResult<u32> {
    if let Some(kind) = sequence.PostgreSQLSequenceType {
        return Ok(kind.oid());
    }
    for table in snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .map_err(|e| ConnError::Session(e.to_string()))?
    {
        if let Some(model) = &table.model_meta {
            for col in &model.Columns {
                if col
                    .PostgreSQLIdentity
                    .as_ref()
                    .is_some_and(|i| i.SequenceID == sequence.ID)
                {
                    return match col.GetType() {
                        astersql_meta_model::mysql::TypeShort => Ok(21),
                        astersql_meta_model::mysql::TypeLong => Ok(23),
                        astersql_meta_model::mysql::TypeLonglong => Ok(20),
                        _ => Err(ConnError::UnsupportedCommand(0)),
                    };
                }
            }
        }
    }
    // Native sequence declarations have the native bigint contract. Historical
    // PG declarations without type provenance are not silently migrated by reads.
    if sequence.PostgreSQLOwner.is_none() {
        Ok(20)
    } else {
        Err(ConnError::UnsupportedCommand(0))
    }
}

// Analyze only the durable, bounded view grammar already accepted by PG CREATE
// VIEW. A missing/stale binding refuses its flag without hiding relation names.
fn standard_table_insertable(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    model: &astersql_meta_model::TableInfo,
    visited: &mut std::collections::BTreeSet<i64>,
) -> Option<bool> {
    if !visited.insert(model.ID) {
        return None;
    }
    if model.View.is_none() {
        return Some(model.Sequence.is_none());
    }
    let view = model.PostgreSQLView.as_ref()?;
    let Some(base_id) = view.RelationID else {
        view.render(model, None, "public", false)?;
        return Some(false);
    };
    let tables = snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .ok()?;
    let base = tables
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .find(|t| t.ID == base_id)?;
    view.render(model, Some(base), "public", false)?;
    let writable = view.Projection.iter().any(|(expr, _)| match expr {
        astersql_meta_model::PostgreSQLCheckExpression::Column(id) => {
            base.Columns.iter().any(|c| {
                c.ID == *id
                    && c.State == astersql_meta_model::StatePublic
                    && !c.Hidden
                    && c.GeneratedExprString.is_empty()
            })
        }
        _ => false,
    });
    Some(writable && standard_table_insertable(snapshot, database, base, visited)?)
}

// These fields share the same durable definitions as pg_attribute/pg_attrdef.
// UPDATE privilege controls visibility, never structural column writability.
pub(crate) fn standard_column_definition(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    model: &astersql_meta_model::TableInfo,
    column: &astersql_meta_model::ColumnInfo,
    field: usize,
) -> ConnResult<Value> {
    let unsupported = || ConnError::UnsupportedCommand(0);
    if field == 43 {
        return standard_column_updatable(
            snapshot,
            database,
            model,
            column.ID,
            &mut Default::default(),
        )
        .map(|v| Value::Text(if v { "YES" } else { "NO" }.into()))
        .ok_or_else(unsupported);
    }
    if (34..=40).contains(&field) {
        return standard_column_identity(snapshot, database, model, column, field);
    }
    let generated = column.PostgreSQLGenerated.as_ref();
    if column.IsGenerated() != generated.is_some() {
        return Err(unsupported());
    }
    if let Some(bound) = generated {
        if bound.render(model, true, &mut Vec::new()).as_deref()
            != Some(column.GeneratedExprString.as_str())
        {
            return Err(unsupported());
        }
        generated_node_tree(bound, model)?;
    }
    let default = if generated.is_some() || column.PostgreSQLIdentity.is_some() {
        None
    } else {
        column_default(column, native_column_type(column)?.0)?
    };
    let has_definition = generated.is_some() || default.is_some();
    if column.PostgreSQLHasDefault.is_some_and(|exists| {
        exists != has_definition || exists != column.PostgreSQLDefaultID.is_some()
    }) || column.PostgreSQLDefaultID.is_some_and(|id| id <= 0)
    {
        return Err(unsupported());
    }
    Ok(match field {
        5 => default.map_or(Value::Null, Value::Text),
        41 => Value::Text(
            if generated.is_some() {
                "ALWAYS"
            } else {
                "NEVER"
            }
            .into(),
        ),
        42 => match generated {
            Some(bound) => Value::Text(
                bound
                    .render(model, false, &mut Vec::new())
                    .ok_or_else(unsupported)?,
            ),
            None => Value::Null,
        },
        _ => unreachable!("validated standard definition field"),
    })
}

fn standard_column_updatable(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    model: &astersql_meta_model::TableInfo,
    column_id: i64,
    visited: &mut std::collections::BTreeSet<i64>,
) -> Option<bool> {
    use astersql_meta_model::PostgreSQLCheckExpression;
    if !visited.insert(model.ID) || model.Sequence.is_some() || model.GetPartitionInfo().is_some() {
        return None;
    }
    let column = model
        .Columns
        .iter()
        .find(|c| c.ID == column_id && !c.Hidden && c.State == astersql_meta_model::StatePublic)?;
    if model.View.is_none() {
        return Some(true);
    }
    let view = model.PostgreSQLView.as_ref()?;
    let Some(base_id) = view.RelationID else {
        view.render(model, None, "public", false)?;
        return Some(false);
    };
    let tables = snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .ok()?;
    let base = tables
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .find(|m| m.ID == base_id)?;
    view.render(model, Some(base), "public", false)?;
    let index = model.Columns.iter().position(|c| c.ID == column.ID)?;
    let PostgreSQLCheckExpression::Column(id) = &view.Projection.get(index)?.0 else {
        return Some(false);
    };
    // PG reports structural writability even for a projected generated source;
    // assignment restrictions are enforced separately by the write path.
    standard_column_updatable(snapshot, database, base, *id, visited)
}

// Resolve the internal dependency by durable IDs in this Execute's database.
// The declaration copy on the column is never a substitute for the live sequence.
pub(crate) fn standard_column_identity(
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
    model: &astersql_meta_model::TableInfo,
    column: &astersql_meta_model::ColumnInfo,
    field: usize,
) -> ConnResult<Value> {
    let unsupported = || ConnError::UnsupportedCommand(0);
    let Some(identity) = &column.PostgreSQLIdentity else {
        // PG18's cycle CASE expression also yields NO for non-identity columns.
        return Ok(if field == 34 || field == 40 {
            Value::Text("NO".into())
        } else {
            Value::Null
        });
    };
    let tables = snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .map_err(|e| ConnError::Session(e.to_string()))?;
    let sequence = tables
        .iter()
        .filter_map(|t| t.model_meta.as_ref())
        .find(|t| t.ID == identity.SequenceID && t.State == astersql_meta_model::StatePublic)
        .ok_or_else(unsupported)?;
    if model.View.is_some()
        || column.PostgreSQLGenerated.is_some()
        || sequence.PostgreSQLSequenceOwner.is_some()
        || sequence.PostgreSQLOwner != model.PostgreSQLOwner
        || sequence.PostgreSQLNamespace.as_ref().map(|n| n.0)
            != model.PostgreSQLNamespace.as_ref().map(|n| n.0)
        || sequence_declared_type(snapshot, database, sequence)?
            != native_column_type(column)?.0 as u32
    {
        return Err(unsupported());
    }
    let config = sequence.Sequence.as_ref().ok_or_else(unsupported)?;
    if config.Increment == 0
        || config.MinValue >= config.MaxValue
        || !(config.MinValue..=config.MaxValue).contains(&config.Start)
    {
        return Err(unsupported());
    }
    Ok(Value::Text(match field {
        34 => "YES".into(),
        35 => if identity.Always {
            "ALWAYS"
        } else {
            "BY DEFAULT"
        }
        .into(),
        36 => config.Start.to_string(),
        37 => config.Increment.to_string(),
        38 => config.MaxValue.to_string(),
        39 => config.MinValue.to_string(),
        40 => if config.Cycle { "YES" } else { "NO" }.into(),
        _ => unreachable!("validated identity field"),
    }))
}

fn invalid_role_privilege() -> ConnError {
    ConnError::PgFunction(astersql_session::runtime::PgFunctionError {
        state: "22023",
        message: "unrecognized role privilege type".into(),
        detail: None,
        hint: None,
        position: None,
    })
}

fn table_privilege_models(
    context: &dyn TiDBContext,
    snapshot: &dyn astersql_infoschema::InfoSchema,
    database: &str,
) -> ConnResult<TablePrivilegeSnapshot> {
    let namespaces = context
        .pg_namespace_facts()
        .transpose()?
        .unwrap_or_default();
    let mut models = snapshot
        .SchemaTableInfos(&astersql_infoschema::CiString::new(database))
        .map_err(|e| ConnError::Session(e.to_string()))?
        .into_iter()
        .filter_map(|t| t.model_meta.as_ref().map(|m| (**m).clone()))
        .collect::<Vec<_>>();
    models.extend(context.pg_local_temporary_models()?);
    let models = models
        .into_iter()
        .map(|m| {
            let (schema, name) = m.PostgreSQLNamespace.as_ref().map_or_else(
                || ("public".to_string(), m.Name.O.clone()),
                |(id, name)| {
                    (
                        namespaces
                            .iter()
                            .find(|f| f.id == *id)
                            .map(|f| f.name.clone())
                            .unwrap_or_default(),
                        name.clone(),
                    )
                },
            );
            (schema, name, m)
        })
        .collect();
    Ok(TablePrivilegeSnapshot { models, namespaces })
}
