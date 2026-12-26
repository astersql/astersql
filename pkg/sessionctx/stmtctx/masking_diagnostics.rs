// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
// Licensed under the Apache License, Version 2.0.
#![allow(non_snake_case, non_upper_case_globals)]
use crate::{errors, StatementContext};
use task_context::{StaticWarnHandler, WarnAppender};
use std::sync::atomic::Ordering;
use astersql_errno::{errcode::*, errname::MySQLErrName};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MaskingPolicyCheck {
    pub PolicyID: i64,
    pub TableID: i64,
    pub ColumnID: i64,
    pub Operation: u8,
}

impl StatementContext {
    pub fn SetRedactDiagnostics(&self) {
        self.ReadsMaskedColumn.store(true, Ordering::Release);
        self.SetRedactTxnDiagnostics();
    }
    pub fn SetRedactTxnDiagnostics(&self) {
        self.WarnHandler.SetRedactor(Some(|err| redact(err, false)));
        self.ExtraWarnHandler
            .SetRedactor(Some(|err| redact(err, false)));
    }
    pub fn ResetMaskingDiagnostics(&self) {
        self.ReadsMaskedColumn.store(false, Ordering::Release);
        self.WarnHandler.SetRedactor(None);
        self.ExtraWarnHandler.SetRedactor(None);
        self.MaskingPolicyChecks.lock().unwrap().clear();
    }
    pub fn RedactExecError(&self, err: errors::SharedError) -> errors::SharedError {
        eval_warning(&self.WarnHandler, err)
    }
    pub fn EvalWarnAppender(&self) -> impl WarnAppender + '_ {
        EvalWarnings(self)
    }
}
struct EvalWarnings<'a>(&'a StatementContext);
impl WarnAppender for EvalWarnings<'_> {
    fn AppendWarning(&self, err: errors::SharedError) {
        self.0.AppendWarning(self.0.RedactExecError(err));
    }
    fn AppendNote(&self, err: errors::SharedError) {
        self.0.AppendNote(self.0.RedactExecError(err));
    }
}
pub(crate) fn eval_warning(
    handler: &StaticWarnHandler,
    err: errors::SharedError,
) -> errors::SharedError {
    if handler.Redacting() {
        redact(err, true)
    } else {
        err
    }
}
fn positions(code: u16) -> Vec<usize> {
    match code {
        ErrWrongValueForType | ErrInvalidJSONData => vec![1],
        ErrInvalidJSONTextInParam => vec![2, 3],
        ErrInvalidJSONType => vec![2],
        ErrRegexp
        | ErrUnknownTimeZone
        | ErrWrongStringLength
        | ErrUnknownLocale
        | ErrCannotConvertString
        | ErrInvalidWeekModeFormat
        | ErrLazyUniquenessCheckFailure
        | ErrUserLockWrongName
        | ErrTimeStampInDSTTransition
        | ErrTooBigPrecision => vec![0],
        _ => MySQLErrName
            .get(&code)
            .map(|m| m.RedactArgPos.clone())
            .unwrap_or_default(),
    }
}
static VERB: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"%[-+# 0]*\d*(?:\.\d+)?[a-zA-Z]").unwrap());
fn redact(err: errors::SharedError, evaluated: bool) -> errors::SharedError {
    let Some(cause) = errors::Cause(Some(&err)) else {
        return err;
    };
    let Some(te) = cause.downcast_ref::<errors::Error>() else {
        return if evaluated {
            errors::NewNoStackError(HIDDEN)
        } else {
            err
        };
    };
    let code = te.Code() as u16;
    let template = te.MessageTemplate();
    let pos = positions(code);
    if !pos.is_empty()
        && MySQLErrName.get(&code).is_some_and(|m| m.Raw == template)
        && VERB.find_iter(template).count() == te.Args().len()
    {
        let mut kept = Vec::new();
        let mut index = 0;
        let masked = VERB.replace_all(template, |m: &regex::Captures<'_>| {
            let i = index;
            index += 1;
            if pos.contains(&i) {
                "?".to_string()
            } else {
                kept.push(te.Args()[i].clone());
                m[0].to_owned()
            }
        });
        return te.FastGen(&masked, &kept);
    }
    if pos.is_empty() && !evaluated {
        return err;
    }
    if code == ErrUnknown && evaluated {
        return errors::NewNoStackError(HIDDEN);
    }
    let text = te.GetMsg();
    let masked = masked_diagnostic(code, &text);
    if text == masked {
        return err;
    }
    te.FastGen(&masked, &[])
}

pub const HIDDEN: &str =
    "the error message is hidden because the statement reads a column masked by a masking policy";
pub fn masked_diagnostic(code: u16, text: &str) -> String {
    if matches!(
        code,
        ErrDBaccessDenied
            | ErrTableaccessDenied
            | ErrColumnaccessDenied
            | ErrSpecificAccessDenied
            | ErrAccessDeniedToMaskedColumn
            | ErrBadDB
            | ErrNoSuchTable
            | ErrBadField
            | ErrBadNull
            | ErrDataTooLong
    ) {
        return text.into();
    }
    if code == ErrUnknown {
        return HIDDEN.into();
    }
    let mark = if text.ends_with("[try again later]") {
        " [try again later]"
    } else {
        ""
    };
    let alias = if code == ErrTruncatedWrongValue {
        Some(ErrWrongValue)
    } else {
        None
    };
    for c in std::iter::once(code).chain(alias) {
        let Some(msg) = MySQLErrName.get(&c) else {
            continue;
        };
        let first = positions(c).into_iter().min().unwrap_or(0);
        let mut rest = text;
        let mut last = 0;
        for (i, m) in VERB.find_iter(&msg.Raw).enumerate() {
            let literal = &msg.Raw[last..m.start()];
            if i == 0 {
                let Some(tail) = rest.strip_prefix(literal) else {
                    break;
                };
                rest = tail;
            } else {
                if literal.is_empty() {
                    break;
                }
                let Some((_, tail)) = rest.split_once(literal) else {
                    break;
                };
                rest = tail;
            }
            if i == first {
                return format!(
                    "{}{}{mark}",
                    &text[..text.len() - rest.len()],
                    VERB.replace_all(&msg.Raw[m.start()..], "?")
                );
            }
            last = m.end();
        }
    }
    let message = MySQLErrName
        .get(&code)
        .map(|msg| VERB.replace_all(&msg.Raw, "?").into_owned())
        .unwrap_or_else(|| HIDDEN.into());
    format!("{message}{mark}")
}
