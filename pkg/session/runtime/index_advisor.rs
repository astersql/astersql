// Copyright 2026 AsterSQL.
// Copyright 2024 PingCAP, Inc.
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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use astersql_executor::recommend_index::RecommendIndexResult;
use astersql_infoschema::infoschema::{CiString, InfoSchema};
use astersql_meta_model::{IndexColumn, IndexInfo, TableInfo};
use astersql_parser_ast as ast;
use astersql_parser_mysql::r#type as mysql;
use astersql_planner_core::{DataSourceProvider, DoOptimize, NewPlanBuilder, context};
use astersql_planner_indexadvisor::{
    indexadvisor::advise_indexes_for_workload,
    model::{Column, Index, Query, Recommendation},
    optimizer::{FieldType, Optimizer},
    options::{AdvisorOptions, OptionValue, fill_options_from_values},
};
use astersql_sessionctx_variable::session::SessionVars;
use astersql_util_hint::NewQBHintHandler;

use super::planning::{SessionDomainDataSourceProvider, plan_context_with_params_and_explain};
use super::system_session::SystemSessionPool;
use super::{ConcreteRecordSet, ConcreteSession, Domain, SessionError, SessionResult};

const RESULT_COLUMNS: [&str; 8] = [
    "database",
    "table",
    "index_name",
    "index_columns",
    "est_index_size",
    "reason",
    "top_impacted_query",
    "create_index_statement",
];

impl ConcreteSession {
    pub(super) fn recommend_index_result(
        &self,
        statement: &ast::RecommendIndexStmt,
    ) -> ConcreteRecordSet {
        let session = self.clone();
        let database = self.current_database();
        let statement = statement.clone();
        ConcreteRecordSet::from_deferred_rows(RESULT_COLUMNS.map(str::to_owned).into(), move || {
            session.recommend_index_rows(&database, &statement)
        })
    }

    fn recommend_index_rows(
        &self,
        database: &str,
        statement: &ast::RecommendIndexStmt,
    ) -> SessionResult<Vec<Vec<String>>> {
        let overrides = statement
            .Options
            .iter()
            .map(|option| {
                let ast::ExprKind::Value(value) = &option.Value.Kind else {
                    return Err(SessionError::new(format!(
                        "invalid value for {}",
                        option.Option
                    )));
                };
                let value = match &value.Datum {
                    ast::ValueDatum::Int64(number) => OptionValue::Integer(*number),
                    ast::ValueDatum::Uint64(number) => OptionValue::Unsigned(*number),
                    ast::ValueDatum::String(text) => OptionValue::Text(text.clone()),
                    _ => {
                        return Err(SessionError::new(format!(
                            "invalid value for {}",
                            option.Option
                        )));
                    }
                };
                Ok((option.Option.to_ascii_lowercase(), value))
            })
            .collect::<SessionResult<Vec<_>>>()?;
        let mut options = AdvisorOptions {
            max_num_indexes: 0,
            max_index_width: 0,
            max_num_query: 0,
            timeout: std::time::Duration::ZERO,
        };
        let schema = self.domain.info_schema();
        let mut stored_options = BTreeMap::new();
        if schema
            .TableByName(
                &CiString::new("mysql"),
                &CiString::new("tidb_kernel_options"),
            )
            .is_ok()
        {
            let pool = SystemSessionPool::new(Arc::clone(&self.domain));
            let session = pool.acquire().map_err(SessionError::new)?;
            for row in session.query(
                "SELECT name, value FROM mysql.tidb_kernel_options WHERE module = 'index_advisor'",
            ).map_err(SessionError::new)? {
                if let [name, value] = row.as_slice() {
                    stored_options.insert(name.clone(), value.clone());
                }
            }
        }
        fill_options_from_values(stored_options, &mut options, &overrides)
            .map_err(SessionError::new)?;

        let from_summary = statement.SQL.is_empty();
        let workload = if from_summary {
            summary_workload(database, options.max_num_query)?
        } else {
            let statements = super::dispatch::split_statement_sql(&statement.SQL);
            if statements.is_empty() {
                return Err(SessionError::new("empty SQLs"));
            }
            statements
                .into_iter()
                .map(|text| Query {
                    alias: String::new(),
                    schema_name: database.to_owned(),
                    text,
                    frequency: 1,
                })
                .collect()
        };
        let optimizer = SessionAdvisorOptimizer {
            schema,
            domain: Arc::clone(&self.domain),
            current_database: database,
        };
        let recommendations =
            advise_indexes_for_workload(&optimizer, workload, &options, from_summary)
                .map_err(SessionError::new)?;
        recommendations
            .into_iter()
            .map(recommendation_row)
            .collect()
    }
}

fn recommendation_row(result: Recommendation) -> SessionResult<Vec<String>> {
    let detail = result
        .index_detail
        .ok_or_else(|| SessionError::new("recommendation is missing index details"))?;
    let impacted: Vec<_> = result
        .top_impacted_queries
        .into_iter()
        .map(|query| serde_json::json!({"Query": query.query, "Improvement": query.improvement}))
        .collect();
    Ok(RecommendIndexResult {
        database: result.database,
        table: result.table,
        index_name: result.index_name,
        index_columns: result.index_columns,
        index_size: detail.index_size.to_string(),
        reason: detail.reason,
        top_impacted_queries_json: serde_json::to_string(&impacted)
            .map_err(|error| SessionError::new(error.to_string()))?,
    }
    .into_row()
    .into())
}

struct SessionAdvisorOptimizer<'a> {
    schema: Arc<dyn InfoSchema>,
    domain: Arc<Domain>,
    current_database: &'a str,
}

impl SessionAdvisorOptimizer<'_> {
    fn table(&self, database: &str, name: &str) -> Result<Arc<TableInfo>, String> {
        self.schema
            .ModelTableInfoByName(&CiString::new(database), &CiString::new(name))
            .map_err(|error| error.to_string())
    }

    fn plan_cost(&self, sql: &str, database: &str, indexes: &[Index]) -> Result<f64, String> {
        let (mut statements, _) = astersql_parser::New()
            .ParseSQL(sql, &[])
            .map_err(|error| error.to_string())?;
        if statements.len() != 1
            || !crate::diagnostic_sql::diagnostic_recommend_index_query_allowed(
                statements[0].as_ref(),
            )
        {
            return Err("index advisor requires a read-only SELECT".to_owned());
        }
        let statement = ast::NodeRef::new(statements.remove(0));
        let mut variables = SessionVars::new();
        variables.SetCurrentDB(database);
        variables.SetSystemVar(astersql_sessionctx_vardef::TiDBOptFixControl, "43817:ON")?;
        let variables = Arc::new(variables);
        let plan_context = plan_context_with_params_and_explain(
            Arc::clone(&variables),
            &[],
            false,
            true,
            false,
            None,
            None,
            ast::SqlDialect::MySQL,
        );
        let (mut builder, _) = NewPlanBuilder()
            .withDataSourceProvider(Arc::new(AdvisorDataSourceProvider {
                stats: SessionDomainDataSourceProvider {
                    domain: Arc::clone(&self.domain),
                },
                indexes: indexes.to_vec(),
            }))
            .Init(
                plan_context.clone(),
                Arc::clone(&self.schema),
                NewQBHintHandler(None),
            );
        let ctx = context::TODO();
        let cost = (|| {
            let mut logical = builder
                .buildResultSetNode(ctx, &statement, false)
                .map_err(|error| error.to_string())?;
            let (_, cost) = DoOptimize(ctx, &plan_context, builder.GetOptFlag(), &mut logical)
                .map_err(|error| error.to_string())?;
            Ok(cost)
        })();
        variables.RestoreScalarSubQueries(Vec::new());
        cost
    }
}

impl Optimizer for SessionAdvisorOptimizer<'_> {
    fn column_type(&self, column: &Column) -> Result<FieldType, String> {
        let table = self.table(&column.schema_name, &column.table_name)?;
        let column = table
            .Columns
            .iter()
            .find(|item| item.Name.L == column.column_name)
            .ok_or_else(|| format!("column {} not found", column.key()))?;
        Ok(match column.GetType() {
            mysql::TypeTiny
            | mysql::TypeShort
            | mysql::TypeLong
            | mysql::TypeLonglong
            | mysql::TypeInt24
            | mysql::TypeYear
            | mysql::TypeBit => FieldType::Integer,
            mysql::TypeFloat | mysql::TypeDouble => FieldType::Float,
            mysql::TypeNewDecimal => FieldType::Decimal,
            mysql::TypeTimestamp | mysql::TypeDate | mysql::TypeDuration | mysql::TypeDatetime => {
                FieldType::DateTime
            }
            mysql::TypeVarchar
            | mysql::TypeVarString
            | mysql::TypeString
            | mysql::TypeEnum
            | mysql::TypeSet => FieldType::String,
            _ => FieldType::Blob,
        })
    }

    fn prefix_contain_index(&self, index: &Index) -> Result<bool, String> {
        let table = self.table(&index.schema_name, &index.table_name)?;
        Ok(table.Indices.iter().any(|existing| {
            existing.Columns.len() >= index.columns.len()
                && existing
                    .Columns
                    .iter()
                    .zip(&index.columns)
                    .all(|(left, right)| left.Name.L == right.column_name)
        }) || (table.PKIsHandle
            && index.columns.len() == 1
            && table.Columns.iter().any(|column| {
                column.Name.L == index.columns[0].column_name
                    && mysql::HasPriKeyFlag(column.GetFlag())
            })))
    }

    fn possible_columns(&self, schema: &str, name: &str) -> Result<Vec<Column>, String> {
        let tables = self
            .schema
            .SchemaTableInfos(&CiString::new(schema))
            .map_err(|error| error.to_string())?;
        Ok(tables
            .iter()
            .filter(|table| {
                !table.is_view && table.columns.iter().any(|column| column.name.lower == name)
            })
            .map(|table| Column::new(schema, &table.name.lower, name))
            .collect())
    }

    fn table_columns(&self, schema: &str, table: &str) -> Result<Vec<Column>, String> {
        Ok(self
            .table(schema, table)?
            .Columns
            .iter()
            .map(|column| Column::new(schema, table, &column.Name.L))
            .collect())
    }

    fn index_name_exists(&self, schema: &str, table: &str, name: &str) -> Result<bool, String> {
        Ok(self
            .table(schema, table)?
            .Indices
            .iter()
            .any(|index| index.Name.L == name))
    }

    fn estimate_index_size(
        &self,
        schema: &str,
        table: &str,
        columns: &[String],
    ) -> Result<f64, String> {
        let table = self.table(schema, table)?;
        let stats_handle = self.domain.stats_handle();
        let stats = stats_handle.lock().map_err(|error| error.to_string())?;
        let stats = stats.stats_meta(table.ID);
        Ok(columns
            .iter()
            .map(|name| {
                let column = table
                    .Columns
                    .iter()
                    .find(|column| &column.Name.L == name)
                    .ok_or_else(|| {
                        format!("column {name} not found in {schema}.{}", table.Name.L)
                    })?;
                Ok(stats
                    .map_or(0, |stats| {
                        stats.columns.get(&column.ID).map_or_else(
                            || stats.realtime_count.saturating_mul(8),
                            |column| column.total_column_size,
                        )
                    })
                    .max(0) as f64)
            })
            .collect::<Result<Vec<_>, String>>()?
            .into_iter()
            .sum())
    }

    fn query_plan_cost(&self, sql: &str, indexes: &[Index]) -> Result<f64, String> {
        self.plan_cost(sql, self.current_database, indexes)
    }

    fn workload_query_plan_cost(&self, query: &Query, indexes: &[Index]) -> Result<f64, String> {
        self.plan_cost(&query.text, &query.schema_name, indexes)
    }
}

struct AdvisorDataSourceProvider {
    stats: SessionDomainDataSourceProvider,
    indexes: Vec<Index>,
}

impl DataSourceProvider for AdvisorDataSourceProvider {
    fn Populate(
        &self,
        ctx: &dyn context::Context,
        plan_context: &astersql_planner_core_base::ContextRef,
        schema: &dyn InfoSchema,
        table: &ast::TableName,
        source: &mut astersql_planner_core_operator_logicalop::DataSource,
    ) -> Result<(), astersql_expression::Error> {
        self.stats
            .Populate(ctx, plan_context, schema, table, source)?;
        let table_info = &mut source.TableInfo;
        for index in self.indexes.iter().filter(|index| {
            index.schema_name == source.DBName.L && index.table_name == table_info.Name.L
        }) {
            let columns = index
                .columns
                .iter()
                .map(|column| {
                    let offset = table_info
                        .Columns
                        .iter()
                        .position(|item| item.Name.L == column.column_name)
                        .ok_or_else(|| {
                            astersql_expression::errors::New(format!(
                                "column {} not found",
                                column.key()
                            ))
                        })?;
                    Ok(IndexColumn {
                        Name: table_info.Columns[offset].Name.clone(),
                        Offset: offset as isize,
                        Length: astersql_parser_types::types::UnspecifiedLength as isize,
                        ..Default::default()
                    })
                })
                .collect::<Result<_, astersql_expression::Error>>()?;
            table_info.Indices.push(IndexInfo {
                ID: -(table_info.Indices.len() as i64 + 1),
                Name: ast::NewCIStr(&index.index_name),
                Table: table_info.Name.clone(),
                Columns: columns,
                State: astersql_meta_model::StatePublic,
                Tp: ast::model::IndexType::Hypo,
                ..Default::default()
            });
        }
        Ok(())
    }
}

fn summary_workload(database: &str, limit: usize) -> SessionResult<BTreeSet<Query>> {
    use astersql_util_stmtsummary as summary;
    let columns = [
        summary::SchemaNameStr,
        summary::QuerySampleTextStr,
        summary::ExecCountStr,
        summary::StmtTypeStr,
        summary::PreparedStr,
        summary::SummaryBeginTimeStr,
        summary::DigestStr,
    ]
    .map(|name| astersql_meta_model::ColumnInfo {
        Name: ast::NewCIStr(name),
        ..Default::default()
    });
    let earliest = chrono::Utc::now().timestamp() - 86400;
    let rows = astersql_util_stmtsummary_v2::ReadGlobalHistoryRows(&columns, earliest)
        .map_err(|error| SessionError::new(error.to_string()))?
        .unwrap_or_else(|| {
            summary::NewStmtSummaryReader(
                None,
                true,
                columns.to_vec(),
                String::new(),
                chrono_tz::UTC,
            )
            .GetStmtSummaryHistoryRows()
        });
    let mut grouped = BTreeMap::new();
    for row in rows {
        let [schema, text, count, kind, prepared, begin, digest] = row.as_slice() else {
            continue;
        };
        if !kind.GetString().eq_ignore_ascii_case("select")
            || prepared.GetInt64() != 0
            || !begin
                .GetMysqlTime()
                .GoTime(chrono_tz::UTC)
                .is_ok_and(|time| time.timestamp() >= earliest)
        {
            continue;
        }
        let mut schema = schema.GetString();
        if astersql_meta_metadef::IsSystemDB(&schema) || astersql_meta_metadef::IsMemDB(&schema) {
            continue;
        }
        if schema.is_empty() {
            schema = database.to_owned();
        }
        let digest = digest.GetString();
        let frequency = count.GetInt64().max(0) as usize;
        grouped
            .entry(digest.clone())
            .and_modify(|query: &mut Query| {
                query.frequency = query.frequency.saturating_add(frequency);
            })
            .or_insert_with(|| Query {
                alias: digest,
                schema_name: schema,
                text: text.GetString(),
                frequency,
            });
    }
    let mut queries: Vec<_> = grouped.into_values().collect();
    queries.sort_by_key(|query| std::cmp::Reverse(query.frequency));
    queries.truncate(limit);
    if queries.is_empty() {
        return Err(SessionError::new(
            "can't get any queries from statements_summary",
        ));
    }
    Ok(queries.into_iter().collect())
}
