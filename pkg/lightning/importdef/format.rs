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

#![allow(non_snake_case, non_upper_case_globals)]
use astersql_parser_ast::{FieldsClause, LinesClause};
pub const ImportIntoDataSource: &str = "data source";

/// LOAD DATA / SELECT INTO 的字段与行分隔配置。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LineFieldsInfo {
    pub FieldsTerminatedBy: String,
    pub FieldsEnclosedBy: String,
    pub FieldsEscapedBy: String,
    pub FieldsOptEnclosed: bool,
    pub LinesStartingBy: String,
    pub LinesTerminatedBy: String,
}
/// 从 AST 的 Fields/Lines 子句构造 `LineFieldsInfo`，缺省为制表符字段与换行行终止。
pub fn NewLineFieldsInfo(
    fields: Option<&FieldsClause>,
    lines: Option<&LinesClause>,
) -> LineFieldsInfo {
    let mut info = LineFieldsInfo {
        FieldsTerminatedBy: "\t".into(),
        FieldsEnclosedBy: String::new(),
        FieldsEscapedBy: "\\".into(),
        FieldsOptEnclosed: false,
        LinesStartingBy: String::new(),
        LinesTerminatedBy: "\n".into(),
    };
    if let Some(fields) = fields {
        if let Some(terminated) = &fields.Terminated {
            info.FieldsTerminatedBy = terminated.clone();
        }
        if let Some(enclosed) = &fields.Enclosed {
            info.FieldsEnclosedBy = enclosed.clone();
        }
        if let Some(escaped) = &fields.Escaped {
            info.FieldsEscapedBy = escaped.clone();
        }
        info.FieldsOptEnclosed = fields.OptEnclosed;
    }
    if let Some(lines) = lines {
        if let Some(starting) = &lines.Starting {
            info.LinesStartingBy = starting.clone();
        }
        if let Some(terminated) = &lines.Terminated {
            info.LinesTerminatedBy = terminated.clone();
        }
    }
    info
}
