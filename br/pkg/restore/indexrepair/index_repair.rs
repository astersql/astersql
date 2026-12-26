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

use astersql_br_pkg_checkpoint::{
    self as cp, CheckpointIngestIndexRepairSQLs as Plan, Context, Error, Result,
};
pub use astersql_br_pkg_restore_ingestrec::{self as rec, IngestRecorder};
pub use astersql_meta_model::{self as model, TableInfo};
use astersql_util_sqlescape::{EscapeSQL, SqlArg};
use serde_json::Value;
use std::sync::Mutex;

const DEFAULT_REPAIR_INDEX_SESSION_COUNT: usize = 10;

/// Each worker owns its session until drop. SQL is escaped before dispatch.
pub trait RepairSession: Send {
    fn execute(&mut self, ctx: &Context, sql: &str) -> Result<()>;
}

pub trait RepairDomain: Send + Sync {
    fn table(&self, schema: &str, table: &str) -> Result<TableInfo>;
    fn table_by_id(&self, id: i64) -> Option<TableInfo>;
    fn schema_name(&self, id: i64) -> Option<String>;
    fn referred_keys(&self, schema: &str, table: &str) -> Vec<rec::ReferredFKInfo>;
    fn create_session(&self) -> Result<Box<dyn RepairSession>>;
}

// Feed the recorder's prefix-coverage and generated-column logic from the same
// restored schema used to resolve the full DDL attributes.
struct Schema<'a>(&'a dyn RepairDomain);
fn project(t: TableInfo) -> rec::TableInfo {
    rec::TableInfo {
        ID: t.ID,
        DBID: t.DBID,
        Name: rec::CIStr::new(t.Name.O),
        PKIsHandle: t.PKIsHandle,
        Columns: t
            .Columns
            .iter()
            .enumerate()
            .map(|(Offset, c)| rec::ColumnInfo {
                Name: rec::CIStr::new(&c.Name.O),
                Offset,
                Hidden: c.Hidden,
                GeneratedExprString: c.GeneratedExprString.clone(),
                Flag: c.GetFlag() as u32,
                Flen: c.GetFlen(),
            })
            .collect(),
        Indices: t
            .Indices
            .into_iter()
            .map(|i| rec::IndexInfo {
                ID: i.ID,
                Name: rec::CIStr::new(i.Name.O),
                Table: rec::CIStr::new(i.Table.O),
                ConditionExprString: i.ConditionExprString,
                Columns: i
                    .Columns
                    .into_iter()
                    .map(|c| rec::IndexColumn {
                        Name: rec::CIStr::new(c.Name.O),
                        Offset: c.Offset as i32,
                        Length: c.Length,
                    })
                    .collect(),
            })
            .collect(),
        ForeignKeys: t
            .ForeignKeys
            .into_iter()
            .map(|f| rec::FKInfo {
                Name: rec::CIStr::new(f.Name.O),
                Cols: f.Cols.into_iter().map(|c| rec::CIStr::new(c.O)).collect(),
                RefCols: f
                    .RefCols
                    .into_iter()
                    .map(|c| rec::CIStr::new(c.O))
                    .collect(),
            })
            .collect(),
    }
}
impl rec::InfoSchema for Schema<'_> {
    fn TableInfoByID(&self, id: i64) -> Option<rec::TableInfo> {
        self.0.table_by_id(id).map(project)
    }
    fn SchemaByID(&self, id: i64) -> Option<rec::DBInfo> {
        self.0.schema_name(id).map(|name| rec::DBInfo {
            ID: id,
            Name: rec::CIStr::new(name),
        })
    }
    fn GetTableReferredForeignKeys(&self, s: &str, t: &str) -> Vec<rec::ReferredFKInfo> {
        self.0.referred_keys(s, t)
    }
    fn TableByName(
        &self,
        s: &rec::CIStr,
        t: &rec::CIStr,
    ) -> std::result::Result<rec::TableInfo, astersql_errors::SharedError> {
        self.0
            .table(&s.O, &t.O)
            .map(project)
            .map_err(|e| astersql_errors::New(e.to_string()))
    }
}

fn generate(dom: &dyn RepairDomain, recorder: &mut IngestRecorder) -> Result<Plan> {
    let schema = Schema(dom);
    let mut plan = Plan::default();
    let convert = |e: astersql_errors::SharedError| Error::new(e.to_string());
    recorder
        .UpdateIndexInfo(&rec::Context, &schema)
        .map_err(convert)?;
    recorder
        .IterateForeignKeys(|record| {
            let s = &record.ChildSchemaNameO;
            let t = &record.ChildTableNameO;
            let table = dom
                .table(s, t)
                .map_err(|e| astersql_errors::New(e.to_string()))?;
            let fk = table
                .ForeignKeys
                .iter()
                .find(|f| f.Name.O == record.FKInfo.Name.O)
                .ok_or_else(|| astersql_errors::New("foreign key disappeared during restore"))?;
            let cols = |names: &[model::ast::CIStr]| {
                names
                    .iter()
                    .map(|c| c.O.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let mut sql = format!(
                "ALTER TABLE %n.%n ADD CONSTRAINT %n FOREIGN KEY ({}) REFERENCES %n.%n ({})",
                cols(&fk.Cols),
                cols(&fk.RefCols)
            );
            for (event, action) in [("DELETE", fk.OnDelete), ("UPDATE", fk.OnUpdate)] {
                if action != 0 {
                    sql.push_str(&format!(
                        " ON {event} {}",
                        model::ast::ReferOptionType(action)
                    ));
                }
            }
            plan.FKSQLs.push(cp::CheckpointForeignKeyUpdateSQL {
                FKID: fk.ID,
                SchemaName: s.clone(),
                TableName: t.clone(),
                FKName: fk.Name.O.clone(),
                AddSQL: sql,
                AddArgs: [s, t, &fk.Name.O, &fk.RefSchema.O, &fk.RefTable.O]
                    .map(|v| Value::String(v.clone()))
                    .to_vec(),
                ..Default::default()
            });
            Ok(())
        })
        .map_err(convert)?;
    recorder
        .Iterate(|table_id, id, info| {
            let s = &info.SchemaName.O;
            let t = &info.TableName.O;
            let table = dom
                .table(s, t)
                .map_err(|e| astersql_errors::New(e.to_string()))?;
            let idx = table
                .Indices
                .iter()
                .find(|i| table.ID == table_id && i.ID == id)
                .ok_or_else(|| astersql_errors::New("index disappeared during restore"))?;
            let mut args = vec![Value::String(s.clone()), Value::String(t.clone())];
            let mut sql = if info.IsPrimary {
                format!(
                    "ALTER TABLE %n.%n ADD PRIMARY KEY ({}) NONCLUSTERED",
                    info.ColumnList
                )
            } else {
                args.push(Value::String(idx.Name.O.clone()));
                let kind = if idx.Unique { "UNIQUE KEY" } else { "INDEX" };
                format!("ALTER TABLE %n.%n ADD {kind} %n({})", info.ColumnList)
            };
            args.extend(info.ColumnArgs.iter().cloned().map(Value::String));
            if !idx.ConditionExprString.is_empty() {
                sql.push_str(&format!(" WHERE {}", idx.ConditionExprString));
            }
            if !idx.Tp.to_string().is_empty() {
                sql.push_str(&format!(" USING {}", idx.Tp));
            }
            if let Some(ft) = &idx.FullTextInfo {
                sql.push_str(&format!(" WITH PARSER {}", ft.ParserType.SQLName()));
            }
            if !idx.Comment.is_empty() {
                sql.push_str(" COMMENT %?");
                args.push(Value::String(idx.Comment.clone()));
            }
            sql.push_str(if idx.Invisible {
                " INVISIBLE"
            } else {
                " VISIBLE"
            });
            sql.push_str(if idx.Global { " GLOBAL" } else { " LOCAL" });
            plan.SQLs.push(cp::CheckpointIngestIndexRepairSQL {
                IndexID: id,
                SchemaName: cp::CIStr::new(s),
                TableName: cp::CIStr::new(t),
                IndexName: idx.Name.O.clone(),
                AddSQL: sql,
                AddArgs: args,
                ..Default::default()
            });
            Ok(())
        })
        .map_err(convert)?;
    Ok(plan)
}

fn render(sql: &str, args: &[Value]) -> Result<String> {
    let args = args
        .iter()
        .map(|v| {
            v.as_str()
                .map(|s| SqlArg::String(s.to_owned()))
                .ok_or_else(|| Error::new("invalid repair SQL argument"))
        })
        .collect::<Result<Vec<_>>>()?;
    EscapeSQL(sql, &args).map_err(|e| Error::new(e.to_string()))
}
fn drop_sql(kind: &str, s: &str, t: &str, name: &str) -> Result<String> {
    render(
        &format!("ALTER TABLE %n.%n DROP {kind} %n"),
        &[s.into(), t.into(), name.into()],
    )
}

struct Job {
    drop: Option<String>,
    add: String,
}
fn phase(
    ctx: &Context,
    sessions: &mut [Box<dyn RepairSession>],
    jobs: &[Job],
    run: impl Fn(&mut dyn RepairSession, &Job) -> Result<()> + Sync,
) -> Result<()> {
    let queue = Mutex::new((jobs.iter(), None));
    std::thread::scope(|scope| {
        for session in sessions.iter_mut().take(jobs.len()) {
            let queue = &queue;
            let run = &run;
            scope.spawn(move || {
                loop {
                    let job = {
                        let mut state = queue.lock().unwrap();
                        if state.1.is_some() {
                            return;
                        }
                        let Some(job) = state.0.next() else { return };
                        job
                    };
                    if let Err(e) = ctx.Err().map_or_else(|| run(session.as_mut(), job), Err) {
                        queue.lock().unwrap().1.get_or_insert(e);
                        return;
                    }
                }
            });
        }
    });
    queue.into_inner().unwrap().1.map_or(Ok(()), Err)
}

/// Repair after schema reload. A missing recorder is valid only when resuming
/// saved SQL. With output storage, drop obsolete objects and export their ADDs.
pub fn RepairIndexes(
    ctx: &Context,
    dom: &dyn RepairDomain,
    recorder: Option<&mut IngestRecorder>,
    manager: Option<&dyn cp::IndexRepairMetaManager>,
    output: Option<&dyn cp::Storage>,
) -> Result<()> {
    if let Some(err) = ctx.Err() {
        return Err(err);
    }
    let saved = manager
        .map(|m| m.ExistsCheckpointIngestIndexRepairSQLs(ctx))
        .transpose()?
        .unwrap_or(false);
    let plan = if saved {
        manager.unwrap().LoadCheckpointIngestIndexRepairSQLs(ctx)?
    } else {
        let plan = generate(
            dom,
            recorder.ok_or_else(|| Error::new("missing index repair checkpoint"))?,
        )?;
        if !plan.SQLs.is_empty() {
            if let Some(m) = manager {
                m.SaveCheckpointIngestIndexRepairSQLs(ctx, &plan)?;
            }
        }
        plan
    };
    if plan.SQLs.is_empty() && plan.FKSQLs.is_empty() {
        return Ok(());
    }
    // Resolve every table and validate replacement states before the first DROP.
    let mut indexes = Vec::new();
    for i in plan.SQLs {
        let (s, t) = (&i.SchemaName.O, &i.TableName.O);
        let table = dom.table(s, t)?;
        let old = table.Indices.iter().any(|idx| idx.ID == i.IndexID);
        if saved && !old {
            if let Some(idx) = table.Indices.iter().find(|idx| idx.Name.O == i.IndexName) {
                if idx.State != model::SchemaState::Public {
                    return Err(Error::new(format!(
                        "index {} on {s}.{t} is still being rebuilt; retry restore after its DDL finishes",
                        i.IndexName
                    )));
                }
                continue;
            }
        }
        indexes.push(Job {
            drop: (!saved || old)
                .then(|| drop_sql("INDEX", s, t, &i.IndexName))
                .transpose()?,
            add: render(&i.AddSQL, &i.AddArgs)?,
        });
    }
    let mut keys = Vec::new();
    for f in plan.FKSQLs {
        let (s, t) = (&f.SchemaName, &f.TableName);
        let table = dom.table(s, t)?;
        let old = table.ForeignKeys.iter().any(|fk| fk.ID == f.FKID);
        if saved && !old && table.ForeignKeys.iter().any(|fk| fk.Name.O == f.FKName) {
            continue;
        }
        keys.push(Job {
            drop: (!saved || old)
                .then(|| drop_sql("FOREIGN KEY", s, t, &f.FKName))
                .transpose()?,
            add: render(&f.AddSQL, &f.AddArgs)?,
        });
    }
    if keys.is_empty() && indexes.is_empty() {
        return Ok(());
    }
    let mut sessions = Vec::new();
    for _ in 0..DEFAULT_REPAIR_INDEX_SESSION_COUNT {
        let mut session = dom.create_session()?;
        session.execute(ctx, "set @@sql_mode=''")?;
        sessions.push(session);
    }
    let remove = |session: &mut dyn RepairSession, j: &Job| match &j.drop {
        Some(sql) => session.execute(ctx, sql),
        None => Ok(()),
    };
    phase(ctx, &mut sessions, &keys, remove)?;
    fail::fail_point!("failed-before-repair-ingest-index", |_| Err(Error::new(
        "failed before repair ingest index"
    )));
    phase(ctx, &mut sessions, &indexes, |session, j| {
        remove(session, j)?;
        if output.is_some() {
            return Ok(());
        }
        fail::fail_point!("failed-before-create-ingest-index", |_| Err(Error::new(
            "failed before create ingest index"
        )));
        session.execute(ctx, &j.add)
    })?;
    if let Some(storage) = output {
        let mut sql = String::from(
            "-- SQLs for rebuilding indexes skipped by PITR restore.\n-- Execute them manually after restore if you need these indexes and foreign keys.\n",
        );
        for job in indexes.iter().chain(&keys) {
            sql.push_str(&job.add);
            sql.push_str(";\n");
        }
        return storage.WriteFile(ctx, "add-index.sql", sql.as_bytes());
    }
    phase(ctx, &mut sessions, &keys, |session, j| {
        session.execute(ctx, &j.add)
    })?;
    fail::fail_point!("failed-after-repair-ingest-index", |_| Err(Error::new(
        "failed after repair ingest index"
    )));
    Ok(())
}
