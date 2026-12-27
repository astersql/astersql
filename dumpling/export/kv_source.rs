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

use std::sync::mpsc::Sender;
use std::sync::{Arc, atomic::Ordering};

use astersql_meta_model::{
    ColumnInfo as ModelColumn, DBInfo, SchemaState, TableInfo, group_3::PolicyInfo,
};
use schema_mysql::r#type::HasNotNullFlag;

use crate::dumpservice_client::{Client, Range};
use crate::kvsource_metadata::{Metadata, MetadataSnapshot};
use crate::kvsource_rows::{KvTableData, column_type, visible_columns};
use crate::kvsource_schema::{create_database, create_policy, create_table};
use crate::schema_projection::{
    ProjectedTableSchemas, build_projected_table_schema, parse_table_schema,
    restore_projected_schema, validate_foreign_key_parents,
};
use crate::{
    ColumnType, Dumper, NewTaskDatabaseMeta, NewTaskPolicyMeta, NewTaskTableMeta, Result,
    ServerType, TaskEnum, columnNamesToSelectFields, errors_new, escapeString, getSpecialComments,
    tableMeta, tcontext,
};

pub(super) struct KvSource {
    client: Client,
    databases: Vec<Database>,
    policies: Vec<PolicyInfo>,
}

struct Database {
    info: DBInfo,
    tables: Vec<Table>,
}

struct Table {
    info: Arc<TableInfo>,
    columns: Arc<[ModelColumn]>,
    meta: tableMeta,
    filtered: bool,
}

pub(super) fn load_kv_tables(
    reader: &Metadata,
    context: &tcontext::Context,
    conf: &crate::Config,
) -> Result<Vec<(DBInfo, Vec<TableInfo>)>> {
    let mut selected = Vec::new();
    for database in reader.databases()? {
        if database.State != SchemaState::Public || !conf.TableFilter.MatchSchema(&database.Name.O)
        {
            continue;
        }
        let mut tables = Vec::new();
        reader.iter_tables(&database, |info| {
            if context.Done() {
                return Err(errors_new("context canceled"));
            }
            if info.State != SchemaState::Public
                || info.IsView()
                || info.IsSequence()
                || !conf.TableFilter.MatchTable(&database.Name.O, &info.Name.O)
            {
                return Ok(());
            }
            tables.push(info);
            Ok(())
        })?;
        if !tables.is_empty() || conf.DumpEmptyDatabase {
            tables.sort_by(|a, b| a.Name.L.cmp(&b.Name.L));
            selected.push((database, tables));
        }
    }
    selected.sort_by(|a, b| a.0.Name.L.cmp(&b.0.Name.L));
    Ok(selected)
}

impl KvSource {
    pub fn prepare(dumper: &Dumper) -> Result<Self> {
        let conf = &dumper.conf;
        let client = Client::new(&conf.DumpService)?;
        let reader = Metadata::new(MetadataSnapshot::new(&dumper.tctx, client.clone())?);
        let mut databases = Vec::new();
        for (database, infos) in load_kv_tables(&reader, &dumper.tctx, conf)? {
            let mut tables = Vec::with_capacity(infos.len());
            for info in infos {
                let visible = visible_columns(&info, conf.includeStoredGeneratedColumns());
                let names = visible
                    .iter()
                    .map(|column| column.Name.O.clone())
                    .collect::<Vec<_>>();
                let (selected, indexes) =
                    conf.columnFilter
                        .applyToColumns(&database.Name.O, &info.Name.O, &names)?;
                let filtered = indexes.len() != visible.len();
                let columns: Arc<[ModelColumn]> = indexes
                    .into_iter()
                    .map(|index| visible[index].clone())
                    .collect::<Vec<_>>()
                    .into();
                let col_types: Vec<_> = columns
                    .iter()
                    .map(|column| {
                        let type_name = column_type(column);
                        let (precision, scale) = if type_name == "DECIMAL" {
                            (column.GetFlen() as i64, column.GetDecimal() as i64)
                        } else {
                            (0, 0)
                        };
                        ColumnType {
                            name: column.Name.O.clone(),
                            database_type_name: type_name.into(),
                            nullable: !HasNotNullFlag(column.GetFlag()),
                            precision,
                            scale,
                        }
                    })
                    .collect();
                let meta = tableMeta {
                    database: database.Name.O.clone(),
                    table: info.Name.O.clone(),
                    source_col_types: col_types.clone(),
                    col_types,
                    selected_field: columnNamesToSelectFields(&selected).join(","),
                    spec_cmts: getSpecialComments(ServerType::ServerTypeDumpService),
                    show_create_table: if conf.NoSchemas {
                        String::new()
                    } else {
                        create_table(&reader, &database, &info)?
                    },
                    show_create_view: String::new(),
                    avg_row_length: 0,
                    has_implicit_row_id: false,
                };
                tables.push(Table {
                    info: Arc::new(info),
                    columns,
                    meta,
                    filtered,
                });
            }
            databases.push(Database {
                info: database,
                tables,
            });
        }
        if !conf.NoSchemas
            && databases
                .iter()
                .flat_map(|db| &db.tables)
                .any(|table| table.filtered)
        {
            project_schemas(&mut databases)?;
        }
        let policies = reader.policies()?;
        dumper.totalTables.store(
            databases.iter().map(|db| db.tables.len()).sum::<usize>() as i64,
            Ordering::SeqCst,
        );
        Ok(Self {
            client,
            databases,
            policies,
        })
    }

    pub fn produce(
        &self,
        dumper: &Dumper,
        context: &tcontext::Context,
        sender: Sender<TaskEnum>,
    ) -> Result<()> {
        let send = |task| {
            if context.Done() {
                return Err(errors_new("context canceled"));
            }
            sender
                .send(task)
                .map_err(|_| errors_new("task channel closed"))
        };
        for policy in &self.policies {
            send(TaskEnum::PolicyMeta(NewTaskPolicyMeta(
                policy.Name.O.clone(),
                create_policy(policy),
            )))?;
        }
        for database in &self.databases {
            if !dumper.conf.NoSchemas {
                send(TaskEnum::DatabaseMeta(NewTaskDatabaseMeta(
                    database.info.Name.O.clone(),
                    create_database(&database.info)?,
                )))?;
            }
            for table in &database.tables {
                if !dumper.conf.NoSchemas {
                    send(TaskEnum::TableMeta(NewTaskTableMeta(
                        database.info.Name.O.clone(),
                        table.info.Name.O.clone(),
                        table.meta.show_create_table.clone(),
                    )))?;
                }
                if dumper.conf.NoData {
                    continue;
                }
                let mut ranges = Vec::new();
                for id in physical_table_ids(&table.info) {
                    let start = astersql_tablecodec::GenTableRecordPrefix(id);
                    let end = start.PrefixNext();
                    ranges.extend(self.client.shards(
                        context,
                        &Range {
                            start: start.0,
                            end: end.0,
                        },
                    )?);
                }
                let total = i32::try_from(ranges.len())
                    .map_err(|_| errors_new("too many dump service shards for table"))?;
                for (index, range) in ranges.into_iter().enumerate() {
                    let data = KvTableData {
                        client: self.client.clone(),
                        table: table.info.clone(),
                        columns: table.columns.clone(),
                        range,
                        iter: None,
                    };
                    send(TaskEnum::TableData(dumper.newTaskTableData(
                        Box::new(table.meta.clone()),
                        Box::new(data),
                        index as i32,
                        total,
                    )))?;
                }
            }
        }
        if context.Done() {
            return Err(errors_new("context canceled"));
        }
        Ok(())
    }
}

fn project_schemas(databases: &mut [Database]) -> Result<()> {
    let mut parser = schema_parser::New();
    let mut schemas = ProjectedTableSchemas::new();
    for database in &mut *databases {
        for table in &mut database.tables {
            let db = &database.info.Name;
            let name = &table.info.Name;
            let sql = &table.meta.show_create_table;
            let schema = if table.filtered {
                build_projected_table_schema(
                    &mut parser,
                    sql,
                    &table
                        .meta
                        .col_types
                        .iter()
                        .map(|col| col.name.clone())
                        .collect::<Vec<_>>(),
                )
            } else {
                parse_table_schema(&mut parser, sql)
            }
            .map_err(|err| {
                errors_new(format!(
                    "failed to analyze schema projection for table `{}`.`{}`: {err}",
                    escapeString(&db.O),
                    escapeString(&name.O)
                ))
            })?;
            if table.filtered {
                table.meta.show_create_table = restore_projected_schema(&schema.create_table)
                    .map_err(|err| {
                        errors_new(format!(
                            "failed to restore schema projection for table `{}`.`{}`: {err}",
                            escapeString(&db.O),
                            escapeString(&name.O)
                        ))
                    })?;
            }
            schemas.insert((db.O.clone(), name.O.clone()), schema);
        }
    }
    for database in databases {
        for table in &database.tables {
            let db = &database.info.Name;
            let name = &table.info.Name;
            validate_foreign_key_parents(
                &db.O,
                &schemas[&(db.O.clone(), name.O.clone())],
                &schemas,
            )
            .map_err(|err| {
                errors_new(format!(
                    "failed to validate schema projection for table `{}`.`{}`: {err}",
                    escapeString(&db.O),
                    escapeString(&name.O)
                ))
            })?;
        }
    }
    Ok(())
}

fn physical_table_ids(table: &TableInfo) -> Vec<i64> {
    table
        .GetPartitionInfo()
        .filter(|partition| !partition.Definitions.is_empty())
        .map(|partition| {
            partition
                .Definitions
                .iter()
                .map(|definition| definition.ID)
                .collect()
        })
        .unwrap_or_else(|| vec![table.ID])
}
