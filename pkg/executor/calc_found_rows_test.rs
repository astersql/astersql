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

use crate::{
    adapter::ExecExecutor, calc_found_rows::CalcFoundRowsExec, physical_plan_runtime::IntegerSeries,
};

fn series(start: i64, end: i64) -> Box<dyn ExecExecutor> {
    Box::new(IntegerSeries::new(
        [Some(start), Some(end), Some(1)],
        8,
        true,
    ))
}

#[test]
fn calc_found_rows_requires_successful_eof_and_resets_on_reopen() {
    let mut exec = CalcFoundRowsExec::new(series(2, 3), series(7, 7));
    let mut out = exec.NewChunk();
    exec.Open().unwrap();
    exec.Next(&mut out).unwrap();
    assert_eq!(out.NumRows(), 2);
    assert_eq!(exec.FoundRows(), None);
    exec.Close().unwrap();
    exec.Close().unwrap();
    assert!(exec.Next(&mut out).is_err());
    exec.Open().unwrap();
    exec.Next(&mut out).unwrap();
    assert_eq!(out.GetRow(0).GetInt64(0), 2);
    for _ in 0..2 {
        exec.Next(&mut out).unwrap();
        assert_eq!(out.NumRows(), 0);
        assert_eq!(exec.FoundRows(), Some(7));
    }
    exec.Close().unwrap();
    exec.Open().unwrap();
    assert_eq!(exec.FoundRows(), None);
    exec.Close().unwrap();
}

#[test]
fn calc_found_rows_empty_page_and_invalid_counts() {
    for (start, end, expected) in [(0, 0, Some(0)), (5, 5, Some(5)), (2, 1, None), (1, 2, None)] {
        let mut exec = CalcFoundRowsExec::new(series(2, 1), series(start, end));
        exec.Open().unwrap();
        let mut out = exec.NewChunk();
        assert_eq!(exec.Next(&mut out).is_ok(), expected.is_some());
        assert_eq!(exec.FoundRows(), expected);
        assert_eq!(out.NumRows(), 0);
        exec.Close().unwrap();
    }
}

#[test]
fn calc_found_rows_cancellation_and_count_open_failure_never_publish() {
    let mut exec = CalcFoundRowsExec::new(
        series(1, 1),
        Box::new(IntegerSeries::new([Some(1), Some(1), Some(0)], 1, true)),
    );
    exec.Open().unwrap();
    let mut output = exec.NewChunk();
    exec.Next(&mut output).unwrap();
    assert_eq!(output.NumRows(), 1);
    assert!(exec.Next(&mut output).is_err());
    assert_eq!(exec.FoundRows(), None);
    exec.Close().unwrap();
    exec.Close().unwrap();
    let killer = std::sync::Arc::new(astersql_util_sqlkiller::sqlkiller::SQLKiller::default());
    killer.SendKillSignal(astersql_util_sqlkiller::sqlkiller::QueryInterrupted);
    let ctx = crate::adapter::ExecutionContext {
        sql_killer: Some(killer),
        ..Default::default()
    };
    exec.Open().unwrap();
    assert!(exec.NextWithContext(&ctx, &mut output).is_err());
    assert_eq!(exec.FoundRows(), None);
    exec.Close().unwrap();
}
