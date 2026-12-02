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

use std::cell::RefCell;
use std::sync::Arc;

use astersql_expression_exprstatic::{ExprContext, NewExprContext, WithNewCollationEnabled};
use astersql_format_textrow::{self as textrow, ColumnInfo, ResultEncoder};
use astersql_meta_model::{ColumnInfo as ModelColumn, TableInfo};
use astersql_table::{Column, DecodeRawRowDataWithMeta};
use schema_mysql::{charset::CharsetNameToID, r#type as mysql};

use crate::dumpservice_client::{Client, Range, Scan};
use crate::{RawBytes, Result, RowReceiver, SQLRowIter, TableDataIR, errors_new, tcontext};

// The SQL AST inside executable columns stays on its writer thread.
thread_local! {
    static ROW_DECODER: RefCell<RowDecoder> = RefCell::new(RowDecoder {
        context: NewExprContext(vec![WithNewCollationEnabled(true)]),
        source_columns: Arc::from([]),
        columns: Vec::new(),
    });
}

struct RowDecoder {
    context: ExprContext,
    source_columns: Arc<[ModelColumn]>,
    columns: Vec<Arc<Column>>,
}

impl RowDecoder {
    fn select_columns(&mut self, columns: &Arc<[ModelColumn]>) -> Result<()> {
        if Arc::ptr_eq(&self.source_columns, columns) {
            return Ok(());
        }
        self.columns = columns
            .iter()
            .map(|column| {
                let mut restored = column.clone();
                restored.DefaultIsExpr = false;
                let original = column.GetOriginDefaultValue();
                if original.is_none() {
                    restored.DefaultValueBit = None;
                }
                restored
                    .SetDefaultValue(original)
                    .map_err(|err| errors_new(err.to_string()))?;
                Ok(Column::New(Box::new(restored)))
            })
            .collect::<Result<_>>()?;
        self.source_columns = columns.clone();
        Ok(())
    }
}

pub(super) fn visible_columns(table: &TableInfo, include_stored: bool) -> Vec<ModelColumn> {
    table
        .Cols()
        .into_iter()
        .flatten()
        .filter(|column| {
            !column.Hidden
                && !column.IsVirtualGenerated()
                && (!column.IsGenerated() || include_stored)
        })
        .cloned()
        .collect()
}

// Reconstruct the server's wire type before applying MySQL driver naming.
pub(super) fn column_type(column: &ModelColumn) -> &'static str {
    let tp = column.GetType();
    let wire_type = match tp {
        mysql::TypeEnum | mysql::TypeSet => mysql::TypeString,
        mysql::TypeTiDBVectorFloat32 => mysql::TypeLongBlob,
        mysql::TypeTinyBlob | mysql::TypeMediumBlob | mysql::TypeLongBlob => mysql::TypeBlob,
        _ => tp,
    };
    crate::kvsource_mysql_driver_type::driver_database_type_name(
        wire_type,
        mysql::HasUnsignedFlag(column.GetFlag()),
        tp != mysql::TypeTiDBVectorFloat32 && column.GetCharset() == "binary",
    )
}

pub(super) struct KvTableData {
    pub client: Client,
    pub table: Arc<TableInfo>,
    pub columns: Arc<[ModelColumn]>,
    pub range: Range,
    pub iter: Option<KvRows>,
}

impl TableDataIR for KvTableData {
    fn Start(&mut self, context: &tcontext::Context, _: &crate::Conn) -> Result<()> {
        self.StartWithoutConn(context)
    }

    fn StartWithoutConn(&mut self, context: &tcontext::Context) -> Result<()> {
        self.iter = None;
        let scan = self.client.scan(context, &self.range)?;
        let mut iter = KvRows {
            scan: Some(scan),
            table: self.table.clone(),
            columns: self.columns.clone(),
            encoder: textrow::NewResultEncoder("utf8mb4"),
            key: Vec::new(),
            value: Vec::new(),
            has_row: false,
            error: None,
            args: vec![RawBytes::default(); self.columns.len()],
        };
        iter.advance();
        if let Some(error) = iter.Error() {
            return Err(error);
        }
        self.iter = Some(iter);
        Ok(())
    }

    fn Rows(&mut self) -> Box<dyn SQLRowIter> {
        Box::new(
            self.iter
                .take()
                .expect("KV table data must start before reading rows"),
        )
    }

    fn Close(&mut self) -> Result<()> {
        self.iter = None;
        Ok(())
    }

    fn RawRows(&mut self) -> Option<&mut crate::Rows> {
        None
    }
}

pub(super) struct KvRows {
    scan: Option<Scan>,
    table: Arc<TableInfo>,
    columns: Arc<[ModelColumn]>,
    encoder: ResultEncoder,
    key: Vec<u8>,
    value: Vec<u8>,
    has_row: bool,
    error: Option<crate::Error>,
    args: Vec<RawBytes>,
}

impl KvRows {
    fn advance(&mut self) {
        if let Some(scan) = &mut self.scan {
            self.has_row = match scan.read_row(&mut self.key, &mut self.value) {
                Ok(has_row) => has_row,
                Err(error) => {
                    self.error = Some(error);
                    false
                }
            };
            if !self.has_row {
                self.scan = None;
            }
        }
    }
}

impl SQLRowIter for KvRows {
    fn Decode(&mut self, receiver: &mut dyn RowReceiver) -> Result<()> {
        if !self.HasNext() {
            return Err(errors_new("KV row iterator has no current row"));
        }
        let key = || hex::encode(&self.key);
        let handle = astersql_tablecodec::DecodeRowKey(astersql_kv::Key(self.key.clone()))
            .map_err(|err| errors_new(format!("decode KV row key {}: {err}", key())))?;
        let (datums, _) = ROW_DECODER.with(|decoder| {
            let mut decoder = decoder.borrow_mut();
            decoder.select_columns(&self.columns)?;
            let decoded = DecodeRawRowDataWithMeta(
                &decoder.context,
                &self.table,
                true,
                handle.as_ref(),
                &decoder.columns,
                &self.value,
            );
            decoder.context.GetEvalCtx().TruncateWarnings(0);
            decoded
                .map_err(|err| errors_new(format!("decode KV row value at key {}: {err}", key())))
        })?;
        let row = textrow::chunk::MutRowFromDatums(datums);
        let row = row.ToRow();
        for (index, (column, destination)) in self.columns.iter().zip(&mut self.args).enumerate() {
            destination.0 = if row.IsNull(index) {
                None
            } else {
                Some(
                    textrow::FormatValueText(
                        &row,
                        index,
                        &ColumnInfo {
                            Table: self.table.Name.O.clone(),
                            Charset: u16::from(CharsetNameToID(column.GetCharset())),
                            Flag: column.GetFlag() as u16,
                            Decimal: column.GetDecimal() as u8,
                            Type: column.GetType(),
                        },
                        &mut self.encoder,
                    )
                    .map_err(|err| errors_new(format!("format KV column {index}: {err}")))?,
                )
            };
        }
        receiver.BindAddress(&mut self.args);
        Ok(())
    }

    fn Next(&mut self) {
        if self.HasNext() {
            self.advance();
        }
    }

    fn Error(&self) -> Option<crate::Error> {
        self.error.clone()
    }

    fn HasNext(&self) -> bool {
        self.error.is_none() && self.has_row
    }

    fn Close(&mut self) -> Result<()> {
        self.scan = None;
        self.has_row = false;
        Ok(())
    }
}
