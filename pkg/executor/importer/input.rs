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

use crate::DataSourceType;
use astersql_meta_model::TableInfo;
use astersql_parser_ast as ast;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
/// 导入选项求值后的类型化取值。
pub enum ImportOptionValue {
    /// 字符串选项值。
    String(String),
    /// 整数选项值。
    Integer(i64),
    /// 布尔选项值（无参选项视为 true）。
    Boolean(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportOption {
    pub Name: String,
    pub Value: Option<ImportOptionValue>,
}

/// Transient resolved arguments. Only the resulting Plan goes into task metadata.
#[derive(Default)]
pub struct Input {
    pub DBName: String,
    pub DBID: i64,
    pub TableInfo: Option<Arc<TableInfo>>,
    pub Path: String,
    pub Format: Option<String>,
    pub DataSourceType: DataSourceType,
    pub ColumnsAndUserVars: Vec<ast::ColumnNameOrUserVar>,
    pub ColumnAssignments: Vec<ast::Assignment>,
    pub Options: Vec<ImportOption>,
    pub UseNewCollate: bool,
}
