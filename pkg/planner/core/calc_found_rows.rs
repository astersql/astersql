// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::ast;
use plannererrors_dependency::{self as errors, errors::SharedError};
use variable_dependency::session::SessionVars;

pub fn should_calc_found_rows(vars: &SessionVars, select: &ast::SelectStmt) -> bool {
    select.SelectStmtOpts.CalcFoundRows && !vars.StmtCtx.IgnoreCalcFoundRows()
}

pub fn revalidate(vars: &SessionVars, node: &dyn ast::Node) -> Result<(), SharedError> {
    if !allowed(node).is_some_and(|s| s.SelectStmtOpts.CalcFoundRows) {
        return Ok(());
    }
    preprocess(Some(vars), node)
}

fn allowed(node: &dyn ast::Node) -> Option<&ast::SelectStmt> {
    let n = node.as_any();
    if let Some(set) = n.downcast_ref::<ast::SetOprStmt>() {
        return allowed(&set.select_list);
    }
    if let Some(list) = n.downcast_ref::<ast::SetOprSelectList>() {
        return allowed(list.selects.first()?.as_ref());
    }
    if let Some(insert) = n.downcast_ref::<ast::InsertStmt>() {
        return allowed(insert.Select.as_deref()?);
    }
    if let Some(view) = n.downcast_ref::<ast::CreateViewStmt>() {
        return allowed(view.Select.as_ref());
    }
    if let Some(trace) = n.downcast_ref::<ast::TraceStmt>() {
        return allowed(trace.Stmt.as_ref());
    }
    if let Some(replay) = n.downcast_ref::<ast::PlanReplayerStmt>() {
        return allowed(replay.Stmt.as_deref()?);
    }
    if let Some(explain) = n.downcast_ref::<ast::ExplainStmt>() {
        return allowed(explain.stmt.as_deref()?);
    }
    n.downcast_ref()
}

pub fn CheckSQLCalcFoundRows(node: &dyn ast::Node) -> Result<(), SharedError> {
    preprocess(None, node)
}

pub fn preprocess(vars: Option<&SessionVars>, node: &dyn ast::Node) -> Result<(), SharedError> {
    if node.as_any().is::<ast::CreateBindingStmt>()
        || node.as_any().is::<ast::DropBindingStmt>()
        || node.as_any().is::<ast::CreateTableStmt>()
    {
        return Ok(());
    }
    let query = node
        .as_any()
        .downcast_ref::<ast::ExplainStmt>()
        .and_then(|e| e.stmt.as_deref())
        .unwrap_or(node);
    let mut check = Checker {
        vars,
        root: allowed(query),
        top: query.as_any().is::<ast::SelectStmt>(),
        set: query.as_any().is::<ast::SetOprStmt>(),
        ..Default::default()
    };
    node.accept(&mut check);
    check.error.map_or(Ok(()), Err)
}

pub fn CheckFoundRowsView(node: &dyn ast::Node) -> Result<(), SharedError> {
    check_view(None, node)
}

pub fn check_view(vars: Option<&SessionVars>, node: &dyn ast::Node) -> Result<(), SharedError> {
    if vars.is_some_and(|v| v.StmtCtx.IgnoreCalcFoundRows()) {
        return Ok(());
    }
    let mut check = Checker {
        vars,
        view: true,
        active: true,
        ..Default::default()
    };
    node.accept(&mut check);
    check.error.map_or(Ok(()), Err)
}

#[derive(Default)]
struct Checker<'a> {
    vars: Option<&'a SessionVars>,
    root: Option<&'a ast::SelectStmt>,
    top: bool,
    set: bool,
    view: bool,
    active: bool,
    depth: usize,
    outer_order: bool,
    error: Option<SharedError>,
}
impl Checker<'_> {
    fn reject(&mut self, reason: &str) -> bool {
        if let Some(vars) = self.vars {
            let mode = vars.GetSystemVar("tidb_enable_noop_functions");
            if matches!(mode.as_deref(), Some("ON" | "WARN")) {
                let sc = &vars.StmtCtx;
                if mode.as_deref() == Some("WARN") {
                    use stmtctx_dependency::errors;
                    let warning = &variable_dependency::error::ErrFunctionsNoopImpl;
                    let message = warning.format(&["SQL_CALC_FOUND_ROWS"]);
                    let warned = sc.GetWarnings().iter().any(|existing| {
                        errors::Cause(existing.Err.as_ref())
                            .as_ref()
                            .and_then(|cause| cause.downcast_ref::<errors::Error>())
                            .is_some_and(|e| {
                                e.Code() == i32::from(warning.code) && e.GetMsg() == message
                            })
                    });
                    if !warned {
                        sc.AppendWarningWithCode(warning.code, message);
                    }
                }
                sc.SetIgnoreCalcFoundRows(true);
                // Continue checking placement even after a valid modifier fell back.
                self.active = false;
                return false;
            }
        }
        self.error = Some(
            errors::ErrNotSupportedYet
                .GenWithStackByArgs(&[format!("SQL_CALC_FOUND_ROWS {reason}").into()]),
        );
        true
    }
    fn outer_item(&self, node: &dyn std::any::Any) -> bool {
        node.downcast_ref::<ast::ByItem>().is_some_and(|item| {
            self.root
                .is_some_and(|s| s.OrderBy.iter().any(|i| std::ptr::eq(i, item)))
        })
    }
}
impl ast::Visitor for Checker<'_> {
    fn enter(&mut self, node: &dyn ast::Node) -> bool {
        if self.error.is_some() {
            return true;
        }
        if let Some(s) = node.as_any().downcast_ref::<ast::SelectStmt>() {
            self.depth += 1;
            if s.SelectStmtOpts.CalcFoundRows && !self.view {
                if !self.root.is_some_and(|root| std::ptr::eq(root, s)) {
                    self.error = Some(
                        errors::ErrCantUseOptionHere
                            .GenWithStackByArgs(&["SQL_CALC_FOUND_ROWS".into()]),
                    );
                    return true;
                }
                if self.set {
                    return self.reject("with set operations");
                }
                if !self.top {
                    return self.reject("outside a top-level SELECT");
                }
                self.active = true;
            }
            if self.active {
                if s.lock_info.as_ref().is_some_and(|l| {
                    l.LockType != ast::SelectLockType::None
                        || l.lock_type != ast::SelectLockType::None
                }) {
                    return self.reject("with locking reads");
                }
                if s.SelectIntoOpt.is_some() {
                    return self.reject("with SELECT INTO");
                }
            }
        }
        if self.active
            && let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>()
        {
            match &expr.Kind {
                ast::ExprKind::WindowFunction { .. } => {
                    return self.reject("with window functions");
                }
                ast::ExprKind::Variable { Value: Some(_), .. } => {
                    return self.reject("with variable assignments");
                }
                ast::ExprKind::Function { FnName, Args, .. } => match FnName.L.as_str() {
                    "rand" if !self.outer_order || self.depth != 1 => {
                        return self.reject("with random expressions outside outer ORDER BY");
                    }
                    "uuid" | "uuid_v4" | "uuid_v7" | "uuid_short" | "sysdate" | "sleep"
                    | "benchmark" | "get_lock" | "is_free_lock" | "is_used_lock"
                    | "release_lock" | "release_all_locks" | "nextval" | "lastval" | "setval"
                    | "setvar" | "random_bytes" | "embed_text" => {
                        return self.reject("with non-repeatable expressions");
                    }
                    "last_insert_id" if !Args.is_empty() => {
                        return self.reject("with session-state changes");
                    }
                    _ => (),
                },
                _ => (),
            }
        }
        false
    }
    fn leave(&mut self, node: &dyn ast::Node) -> bool {
        if node.as_any().is::<ast::SelectStmt>() {
            self.depth -= 1;
        }
        self.error.is_none()
    }
    fn enter_embedded(&mut self, node: &dyn std::any::Any) -> bool {
        if self.outer_item(node) {
            self.outer_order = true;
        }
        false
    }
    fn leave_embedded(&mut self, node: &dyn std::any::Any) -> bool {
        if self.outer_item(node) {
            self.outer_order = false;
        }
        self.error.is_none()
    }
}
