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

use astersql_infoschema::{CiString, DBInfo, InfoSchema, SchemaRef, Table};
use astersql_sessionctx_sessionstates::SessionStates;
use std::collections::BTreeMap;

/// Source metadata resolved by the submitter, including expanded views.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceTable {
    pub DBID: i64,
    pub ID: i64,
    pub Revision: u64,
}

/// Everything a query worker needs to reproduce the submitting SELECT.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct QuerySource {
    pub ReadTS: u64,
    pub SchemaVersion: i64,
    /// 查询捕获时的 Unix 秒时间戳，作为查询 chunk 的编码时间戳。
    #[serde(alias = "Timestamp")]
    pub EncodeTimestamp: i64,
    pub Tables: Vec<SourceTable>,
    pub SessionStates: SessionStates,
    /// 提交会话是否处于物化视图维护；SessionStates 不携带该标志。
    #[serde(default)]
    pub InMViewMaintenance: bool,
}

/// Concrete sessions bind their existing setters/decoders here. No SQL or
/// transaction implementation is duplicated in the importer.
pub trait QuerySessionStates {
    fn Status(&self) -> u32;
    fn DecodeQueryStates(&self, states: &SessionStates) -> Result<(), String>;
}

pub const IMPORT_QUERY_WORKER_VARS: &[&str] = &[
    "tidb_snapshot",
    "tidb_read_staleness",
    "tidb_txn_read_ts",
    "tidb_enable_external_ts_read",
    "autocommit",
    "tidb_txn_mode",
    "tx_isolation",
    "transaction_isolation",
    "tx_read_only",
    "transaction_read_only",
    "tidb_mem_quota_query",
];

impl QuerySource {
    /// Copy before filtering; restoration never mutates the reusable capture.
    pub fn RestoreStates(&self, worker: &impl QuerySessionStates) -> Result<(), String> {
        let mut states = self.SessionStates.clone();
        states.SystemVars.retain(|name, _| {
            !IMPORT_QUERY_WORKER_VARS.contains(&name.as_str())
                && !astersql_sessionctx_variable::GetSysVar(name)
                    .is_some_and(|var| var.InternalSessionVariable)
        });
        states.Status = worker.Status();
        states.Warnings.clear();
        worker.DecodeQueryStates(&states)
    }

    /// Rebuild from real MVCC metadata, not the current catalog. Preserve the
    /// submitter's schema version while checking every resolved table revision.
    pub fn BuildMinimalInfoSchema(
        &self,
        store: &dyn astersql_kv::Storage,
        parent: &dyn InfoSchema,
    ) -> Result<SchemaRef, String> {
        self.BuildMinimalInfoSchemaWithCharsetPolicy(store, parent, true)
    }

    /// Go defaults TreatOldVersionUTF8AsUTF8MB4 to true. An embedding with a
    /// nondefault compatibility policy can pass it explicitly without altering
    /// the immutable snapshot or duplicating metadata loading.
    pub fn BuildMinimalInfoSchemaWithCharsetPolicy(
        &self,
        store: &dyn astersql_kv::Storage,
        parent: &dyn InfoSchema,
        treat_old_utf8_as_utf8mb4: bool,
    ) -> Result<SchemaRef, String> {
        let reader = astersql_meta::SnapshotReader::new(
            store.GetSnapshot(astersql_kv::NewVersion(self.ReadTS)),
        );
        let mut databases: BTreeMap<i64, DBInfo> = BTreeMap::new();
        for src in &self.Tables {
            if !databases.contains_key(&src.DBID) {
                let db = reader
                    .get_database(src.DBID)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| {
                        format!(
                            "source database {} not found at the import query snapshot",
                            src.DBID
                        )
                    })?;
                databases.insert(
                    src.DBID,
                    DBInfo {
                        id: db.ID,
                        name: CiString::new(db.Name.O),
                        ..Default::default()
                    },
                );
            }
            let mut table = reader
                .get_table(src.DBID, src.ID)
                .map_err(|e| e.to_string())?
                .filter(|table| table.Revision == src.Revision)
                .ok_or_else(|| {
                    format!(
                        "source table {} changed before the import query snapshot",
                        src.ID
                    )
                })?;
            // Preserve the order of Go's legacy conversions: upgrade old utf8
            // first, then lowercase pre-v3 charset/collation metadata.
            if table.Version < astersql_meta_model::TableInfoVersion2 && treat_old_utf8_as_utf8mb4 {
                if table.Charset == "utf8" {
                    table.Charset = "utf8mb4".into();
                    table.Collate = "utf8mb4_bin".into();
                }
                for column in &mut table.Columns {
                    if column.Version < astersql_meta_model::ColumnInfoVersion2
                        && column.GetCharset() == "utf8"
                    {
                        column.SetCharset("utf8mb4".into());
                        column.SetCollate("utf8mb4_bin".into());
                    }
                }
            }
            if table.Version < astersql_meta_model::TableInfoVersion3 {
                table.Charset = table.Charset.to_ascii_lowercase();
                table.Collate = table.Collate.to_ascii_lowercase();
                for column in &mut table.Columns {
                    column.SetCharset(column.GetCharset().to_ascii_lowercase());
                    column.SetCollate(column.GetCollate().to_ascii_lowercase());
                }
            }
            table.DBID = src.DBID;
            table.TableCacheStatusType = astersql_meta_model::TableCacheStatusDisable;
            databases
                .get_mut(&src.DBID)
                .unwrap()
                .tables
                .push(Table::from_model(table).0);
        }
        let mut dbs: Vec<_> = databases.into_values().collect();
        let mut builder = astersql_infoschema::builder::NewBuilder(0, Default::default(), false)
            .WithCrossKS(true);
        builder.InitWithDBInfos(
            &mut dbs,
            parent
                .AllPlacementPolicies()
                .into_iter()
                .map(|p| (*p).clone())
                .collect(),
            Vec::new(),
            self.SchemaVersion,
        );
        Ok(builder.Build(self.ReadTS))
    }
}

pub fn ParseImportQuery(
    sql: &str,
    mode: astersql_parser_mysql::r#const::SQLMode,
) -> Result<Box<astersql_parser_ast::ImportIntoStmt>, astersql_parser::errors::SharedError> {
    use astersql_parser::errors;
    use astersql_parser_ast as ast;
    let mut parser = astersql_parser::New();
    parser.SetSQLMode(mode);
    let mut stmt = parser
        .ParseOneStmt(sql, "", "")?
        .into_any()
        .downcast::<ast::ImportIntoStmt>()
        .map_err(|_| errors::New("import query requires a SELECT"))?;
    let query = stmt
        .Select
        .as_deref_mut()
        .ok_or_else(|| errors::New("import query requires a SELECT"))?;
    struct Sequence(bool);
    impl ast::InPlaceVisitor for Sequence {
        fn enter(&mut self, node: &mut dyn ast::Node) -> bool {
            if let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>()
                && let ast::ExprKind::Function { FnName, .. } = &expr.Kind
                && matches!(FnName.L.as_str(), "nextval" | "lastval" | "setval")
            {
                self.0 = true;
            }
            self.0
        }
        fn leave(&mut self, _: &mut dyn ast::Node) -> bool {
            !self.0
        }
    }
    let mut sequence = Sequence(false);
    ast::Walk(query, &mut sequence);
    if sequence.0 {
        return Err(astersql_util_dbterror_plannererrors::ErrNotSupportedYet
            .GenWithStackByArgs(&["sequences in IMPORT INTO FROM SELECT".into()]));
    }
    Ok(stmt)
}

pub fn CheckSourceTable(table: &astersql_meta_model::TableInfo) -> Result<(), &'static str> {
    if astersql_meta_autoid::is_mem_schema_id(table.ID) {
        return Err("virtual source tables in IMPORT INTO FROM SELECT");
    }
    if table.TempTableType != astersql_meta_model::TempTableNone {
        return Err("temporary source tables in IMPORT INTO FROM SELECT");
    }
    if table.IsSequence() {
        return Err("sequences in IMPORT INTO FROM SELECT");
    }
    Ok(())
}

pub(crate) fn newQuerySourceAtSnapshot(
    ctx: &astersql_kv::Context,
    store: &dyn astersql_kv::Storage,
    read_ts: u64,
    db_id: i64,
    ids: &[i64],
    capture: impl FnOnce() -> Result<(SessionStates, bool), String>,
) -> Result<QuerySource, String> {
    if ids
        .iter()
        .copied()
        .any(astersql_meta_autoid::is_mem_schema_id)
    {
        return Err("virtual source tables in IMPORT INTO FROM SELECT".into());
    }
    let reader =
        astersql_meta::SnapshotReader::new(store.GetSnapshot(astersql_kv::NewVersion(read_ts)));
    let version = reader.get_schema_version()?;
    let infos = reader
        .get_tables(ctx, db_id, ids)
        .map_err(|e| e.to_string())?;
    let mut tables = Vec::with_capacity(ids.len());
    for (&id, info) in ids.iter().zip(infos) {
        let table = info
            .ok_or_else(|| format!("source table {id} not found at the import query snapshot"))?;
        CheckSourceTable(&table)?;
        tables.push(SourceTable {
            DBID: db_id,
            ID: id,
            Revision: table.Revision,
        });
    }
    let (states, maintenance) = capture()?;
    QuerySource::New(read_ts, version, tables, states, maintenance)
}

impl QuerySource {
    pub fn New(
        read_ts: u64,
        version: i64,
        tables: Vec<SourceTable>,
        states: SessionStates,
        maintenance: bool,
    ) -> Result<Self, String> {
        Ok(Self {
            ReadTS: read_ts,
            SchemaVersion: version,
            Tables: tables,
            EncodeTimestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_secs() as i64,
            SessionStates: states,
            InMViewMaintenance: maintenance,
        })
    }
}
