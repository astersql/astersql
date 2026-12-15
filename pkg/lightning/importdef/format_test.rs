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

use super::{LineFieldsInfo, NewLineFieldsInfo};
use astersql_parser_ast::LoadDataStmt;
/// 单条用例：SQL 文本与期望的 `LineFieldsInfo`。
struct LineFieldsCase {
    name: &'static str,
    sql: &'static str,
    expected: LineFieldsInfo,
}

/// 构造期望的行/字段分隔信息，减少用例表中的样板代码。
fn expected(
    fields_terminated_by: &str,
    fields_enclosed_by: &str,
    fields_escaped_by: &str,
    fields_opt_enclosed: bool,
    lines_starting_by: &str,
    lines_terminated_by: &str,
) -> LineFieldsInfo {
    LineFieldsInfo {
        FieldsTerminatedBy: fields_terminated_by.to_owned(),
        FieldsEnclosedBy: fields_enclosed_by.to_owned(),
        FieldsEscapedBy: fields_escaped_by.to_owned(),
        FieldsOptEnclosed: fields_opt_enclosed,
        LinesStartingBy: lines_starting_by.to_owned(),
        LinesTerminatedBy: lines_terminated_by.to_owned(),
    }
}

/// 解析若干 LOAD DATA SQL，确认 `NewLineFieldsInfo` 正确吸收 FIELDS/LINES 子句。
#[test]
#[allow(non_snake_case)]
fn TestNewLineFieldsInfo() {
    // 覆盖默认值及各子句单独覆盖的场景。
    let cases = vec![
        LineFieldsCase {
            name: "defaults",
            sql: "load data infile 'a' into table t",
            expected: expected("\t", "", "\\", false, "", "\n"),
        },
        LineFieldsCase {
            name: "fields terminated by",
            sql: "load data infile 'a' into table t fields terminated by 'a'",
            expected: expected("a", "", "\\", false, "", "\n"),
        },
        LineFieldsCase {
            name: "fields optionally enclosed by",
            sql: "load data infile 'a' into table t fields optionally enclosed by 'a'",
            expected: expected("\t", "a", "\\", true, "", "\n"),
        },
        LineFieldsCase {
            name: "fields enclosed by",
            sql: "load data infile 'a' into table t fields enclosed by 'a'",
            expected: expected("\t", "a", "\\", false, "", "\n"),
        },
        LineFieldsCase {
            name: "fields escaped by",
            sql: "load data infile 'a' into table t fields escaped by 'a'",
            expected: expected("\t", "", "a", false, "", "\n"),
        },
        LineFieldsCase {
            name: "lines starting by",
            sql: "load data infile 'a' into table t lines starting by 'a'",
            expected: expected("\t", "", "\\", false, "a", "\n"),
        },
        LineFieldsCase {
            name: "lines terminated by",
            sql: "load data infile 'a' into table t lines terminated by 'aa'",
            expected: expected("\t", "", "\\", false, "", "aa"),
        },
    ];

    let mut parser = astersql_parser::New();
    for case in cases {
        // 先解析为 AST，再下转型为 LoadDataStmt 以取出 Fields/Lines 子句。
        let statement = parser
            .ParseOneStmt(case.sql, "", "")
            .unwrap_or_else(|error| panic!("parse {}: {error}", case.sql));
        let load_data = statement
            .into_any()
            .downcast::<LoadDataStmt>()
            .expect("LOAD DATA must produce LoadDataStmt");
        let actual = NewLineFieldsInfo(load_data.FieldsInfo.as_ref(), load_data.LinesInfo.as_ref());
        assert_eq!(case.expected, actual, "{}", case.name);
    }
}
