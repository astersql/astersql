// Copyright 2026 AsterSQL.

use astersql_parser_ast as ast;
use astersql_parser_mysql::r#const::SQLMode;

pub struct TestSession(pub &'static str);

impl super::ImportSessionContext for TestSession {
    fn SQLMode(&self) -> SQLMode {
        SQLMode(0)
    }
    fn SystemVariable(&self, _: &str) -> Option<String> {
        None
    }
    fn DistSQLScanConcurrency(&self) -> usize {
        15
    }
    fn User(&self) -> String {
        "root".into()
    }
    fn Keyspace(&self) -> String {
        String::new()
    }
    fn LocationID(&self) -> String {
        "UTC".into()
    }
    fn FormatColumnOrUserVariable(&self, col: &ast::ColumnNameOrUserVar) -> Result<String, String> {
        Ok(col.ColumnName.as_ref().unwrap().Name.O.clone())
    }
    fn FormatAssignment(&self, value: &ast::Assignment) -> Result<String, String> {
        Ok(format!(
            "{}={}",
            value.Column.Name.O,
            match &value.Expr.Kind {
                ast::ExprKind::Value(v) => v.text(),
                _ => unreachable!(),
            }
        ))
    }
    fn RedactURL(&self, value: &str) -> String {
        ast::misc::redact_url(value)
    }
    fn IsNextGen(&self) -> bool {
        false
    }
    fn SEMEnabled(&self) -> bool {
        false
    }
    fn MaxDistTaskNodes(&self) -> i32 {
        1
    }
    fn AutoMaxDistTaskNodes(&self) -> Result<i32, String> {
        unreachable!()
    }
    fn DefaultCloudStorageURI(&self) -> String {
        self.0.into()
    }
}
