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

use super::*;
use std::{cell::RefCell, rc::Rc};

const OPEN: &str = "coprocessor open failed";
const NEXT: &str = "coprocessor next failed";
const CANCEL: &str = "context canceled";
const CLOSE: &str = "coprocessor close failed";
const SEND: &str = "coprocessor send failed";
const MARSHAL: &str = "marshal failed";

#[derive(Clone, Copy, Default, Debug)]
struct Case {
    rows: &'static [i64],
    open_error: bool,
    next_error: Option<&'static str>,
    close_error: bool,
    send_error: bool,
    marshal_error: bool,
    build_error: bool,
    encoding: u8,
}

type Events = Rc<RefCell<Vec<&'static str>>>;

struct TestExecutor {
    case: Case,
    events: Events,
}

impl CopChunk for Vec<i64> {
    type Datum = i64;
    fn reset(&mut self) {
        self.clear();
    }
    fn num_rows(&self) -> usize {
        self.len()
    }
    fn datum(&self, row: usize, column: usize) -> i64 {
        assert_eq!(column, 0);
        self[row]
    }
}

#[derive(Clone)]
struct Context;

impl CopHandlerContext for Context {
    fn with_trace_info(self, _: TraceInfo) -> Self {
        self
    }
    fn with_trace_log_fields(self, _: &TraceInfo) -> Self {
        self
    }
}

impl DagExecutor<Context> for TestExecutor {
    type Error = String;
    type Chunk = Vec<i64>;
    type FieldType = ();

    fn open(&mut self, _: &Context) -> Result<(), String> {
        self.events.borrow_mut().push("open");
        if self.case.open_error {
            return Err(OPEN.into());
        }
        Ok(())
    }
    fn close(&mut self) -> Result<(), String> {
        self.events.borrow_mut().push("close");
        if self.case.close_error {
            return Err(CLOSE.into());
        }
        Ok(())
    }
    fn new_cache_chunk(&self) -> Vec<i64> {
        vec![]
    }
    fn return_field_types(&self) -> Vec<()> {
        vec![()]
    }
    fn next(&mut self, _: &Context, chunk: &mut Vec<i64>) -> Result<(), String> {
        if let Some(error) = self.case.next_error {
            return Err(error.into());
        }
        chunk.extend_from_slice(std::mem::take(&mut self.case.rows));
        Ok(())
    }
}

struct Backend(TestExecutor);

impl CoprocessorBackend for Backend {
    type Context = Context;
    type Error = String;
    type Range = ();
    type ExecutorSpec = &'static str;
    type TimeZone = ();
    type Roles = ();
    type Plan = ();
    type Executor = TestExecutor;
    type Chunk = Vec<i64>;
    type Datum = i64;
    type FieldType = ();

    fn decode_dag_request(
        &mut self,
        data: &[u8],
    ) -> Result<DAGRequest<Self::ExecutorSpec>, String> {
        Ok(DAGRequest {
            user: None,
            time_zone_name: String::new(),
            time_zone_offset: 0,
            flags: 0,
            executors: vec!["CLUSTER_SLOW_QUERY"],
            output_offsets: vec![0],
            encode_type: match data[0] {
                0 => EncodeType::TypeDefault,
                1 => EncodeType::TypeChunk,
                n => EncodeType::Unknown(n.into()),
            },
            collect_execution_summaries: false,
        })
    }
    fn error(&self, message: String) -> String {
        message
    }
    fn error_stack(&self, error: &String) -> String {
        error.clone()
    }
    fn privilege_manager_available(&self) -> bool {
        false
    }
    fn set_request_user(&mut self, _: &str, _: &str) {
        unreachable!()
    }
    fn match_identity(&self, _: &Context, _: &str, _: &str) -> Option<(String, String)> {
        unreachable!()
    }
    fn auth_without_verification(&self, _: &str, _: &str) -> bool {
        unreachable!()
    }
    fn default_roles(&self, _: &Context, _: &str, _: &str) {
        unreachable!()
    }
    fn set_authenticated_user(&mut self, _: String, _: String, _: ()) {
        unreachable!()
    }
    fn construct_time_zone(&self, _: &str, _: i64) -> Result<(), String> {
        Ok(())
    }
    fn set_time_zone_and_statement_flags(&mut self, _: (), _: u64) {}
    fn build_physical_plan(
        &mut self,
        _: &[()],
        specs: &[Self::ExecutorSpec],
    ) -> Result<(), String> {
        assert_eq!(specs, &["CLUSTER_SLOW_QUERY"]);
        Ok(())
    }
    fn inject_extra_projection(&mut self, _: ()) {}
    fn build_executor(&mut self, _: &Context, _: ()) -> Result<TestExecutor, String> {
        Ok(TestExecutor {
            case: self.0.case,
            events: self.0.events.clone(),
        })
    }
    fn consume_statement_memory(&mut self, _: i64) {}
    fn serialized_chunk_size(&self, chunk: &TipbChunk) -> usize {
        chunk.rows_data.len()
    }
    fn debug(&mut self, _: &Context, _: &str) {}
    fn encode_chunk(&self, chunk: &Vec<i64>, fields: &[()]) -> Vec<u8> {
        assert_eq!(fields.len(), 1);
        chunk.iter().flat_map(|n| n.to_le_bytes()).collect()
    }
    fn encode_value(&self, datum: i64, _: &()) -> Result<Vec<u8>, String> {
        Ok(datum.to_le_bytes().to_vec())
    }
    fn marshal_select_response(&self, response: &SelectResponse) -> Result<Vec<u8>, String> {
        assert_eq!(*self.0.events.borrow(), ["open"]);
        if self.0.case.marshal_error {
            return Err(MARSHAL.into());
        }
        Ok(response
            .chunks
            .iter()
            .flat_map(|c| c.rows_data.iter().copied())
            .collect())
    }
    fn marshal_chunk(&self, chunk: &TipbChunk) -> Result<Vec<u8>, String> {
        Ok(chunk.rows_data.clone())
    }
    fn marshal_stream_response(&self, response: &StreamResponse) -> Result<Vec<u8>, String> {
        Ok(response.data.clone())
    }
}

struct TestStream {
    responses: Vec<CoprocessorResponse>,
    send_error: bool,
}

impl CoprocessorStream<String> for TestStream {
    fn send(&mut self, response: CoprocessorResponse) -> Result<(), String> {
        self.responses.push(response);
        if self.send_error {
            return Err(SEND.into());
        }
        Ok(())
    }
}

#[test]
fn TestCoprocessorExecutorClose() {
    let empty = Case::default();
    let rows = Case {
        rows: &[1, 2],
        ..empty
    };
    let close = Case {
        close_error: true,
        ..empty
    };
    for streaming in [false, true] {
        for (case, expected) in [
            (empty, ""),
            (rows, ""),
            (
                Case {
                    encoding: 1,
                    ..rows
                },
                "",
            ),
            (
                Case {
                    open_error: true,
                    ..close
                },
                OPEN,
            ),
            (
                Case {
                    next_error: Some(NEXT),
                    ..close
                },
                NEXT,
            ),
            (
                Case {
                    next_error: Some(CANCEL),
                    ..close
                },
                CANCEL,
            ),
            (
                Case {
                    rows: &[1],
                    encoding: 100,
                    ..close
                },
                "unknown DAG encode type: 100",
            ),
            (close, if streaming { "" } else { CLOSE }),
            (
                Case {
                    rows: &[1],
                    send_error: true,
                    ..close
                },
                "",
            ),
            (
                Case {
                    next_error: Some(NEXT),
                    send_error: true,
                    ..close
                },
                NEXT,
            ),
            (
                Case {
                    build_error: true,
                    ..empty
                },
                "unsupported request type -1",
            ),
            (
                Case {
                    marshal_error: true,
                    ..close
                },
                MARSHAL,
            ),
        ] {
            if (!streaming && case.send_error) || (streaming && case.marshal_error) {
                continue;
            }
            let events = Events::default();
            let mut handler = NewCoprocessorDAGHandler(Backend(TestExecutor {
                case,
                events: events.clone(),
            }));
            let request = CoprocessorRequest {
                request_type: if case.build_error { -1 } else { REQ_TYPE_DAG },
                data: vec![case.encoding],
                ranges: vec![],
                source_statement: None,
            };
            let responses = if streaming {
                let mut stream = TestStream {
                    responses: vec![],
                    send_error: case.send_error,
                };
                let result = handler.HandleStreamRequest(Context, &request, &mut stream);
                assert_eq!(
                    result,
                    if case.send_error {
                        Err(SEND.into())
                    } else {
                        Ok(())
                    }
                );
                stream.responses
            } else {
                vec![handler.HandleRequest(Context, &request)]
            };
            let lifecycle: &[&str] = if case.build_error {
                &[]
            } else {
                &["open", "close"]
            };
            assert_eq!(
                events.borrow().as_slice(),
                lifecycle,
                "{streaming} {case:?}"
            );
            if !expected.is_empty() || !case.rows.is_empty() || !streaming {
                assert_eq!(responses[0].other_error, expected, "{streaming} {case:?}");
            }
            if expected.is_empty() && !case.send_error {
                assert!(responses.iter().all(|r| r.other_error.is_empty()));
                let data: Vec<_> = responses.into_iter().flat_map(|r| r.data).collect();
                let want: Vec<_> = case.rows.iter().flat_map(|n| n.to_le_bytes()).collect();
                assert_eq!(data, want);
            }
        }
    }
}
