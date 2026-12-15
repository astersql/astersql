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

use crate::{NewRangeWorker, Task};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[test]
#[allow(non_snake_case)]
fn TestRangeWorkerTaskPanic() {
    for count in [1, 2] {
        let continued = Arc::new(AtomicBool::new(false));
        let seen = continued.clone();
        let worker = NewRangeWorker(
            "test".into(),
            move |task| {
                if task.StartTid == 1 {
                    panic!("mock panic in processTask");
                }
                seen.store(task.EndTid == 3, Ordering::Release);
                Ok(())
            },
            1,
            count,
            0.0,
        );
        worker.LoadStats();
        for id in 1..=count as i64 {
            worker.SendTask(Task {
                StartTid: id,
                EndTid: id + 1,
            });
        }
        worker.Wait();
        assert_eq!(worker.completed_task_count(), count);
        assert_eq!(continued.load(Ordering::Acquire), count == 2);
    }
}
