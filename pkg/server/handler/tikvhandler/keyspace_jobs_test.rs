// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::keyspace_jobs::*;
use astersql_domain_crossks::Cancellation;
use astersql_session::runtime::{
    CreateAnalyzeSession,
    system_session::{SystemSessionCallbacks, SystemSessionPool},
};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::Duration;

// The production admission guard is process-wide.
pub(super) static SERIAL: Mutex<()> = Mutex::new(());
const ONE: &[u8] = br#"{"keyspaces":["ks1"]}"#;

#[test]
fn TestKeyspaceActiveJobs() {
    let _guard = SERIAL.lock().unwrap();
    for body in [
        "",
        "null",
        r#"[["ks"]]"#,
        "{}",
        r#"{"keyspaces":[]}"#,
        r#"{"keyspaces":[""]}"#,
        r#"{"keyspaces":["SYSTEM"]}"#,
        r#"{"keyspaces":["ks","bad.name"]}"#,
        r#"{"keyspaces":["https://user:secret@host"]}"#,
        r#"{"keyspaces":["ks"],"concurrency":"2"}"#,
        r#"{"keyspaces":["ks"],"concurrency":1.5}"#,
        r#"{"keyspaces":["ks"]} {}"#,
        r#"{"keyspaces":["ks"]} trailing"#,
    ] {
        let (code, error) = serve("POST", body.as_bytes(), None, |_, _| {
            panic!("invalid request")
        })
        .unwrap_err();
        assert_eq!(code, 400);
        assert!(!error.contains("secret"));
    }
    assert_eq!(
        serve("GET", ONE, None, |_, _| unreachable!())
            .unwrap_err()
            .0,
        405
    );
    let mut body = ONE.to_vec();
    body.resize(MAX_BYTES, b' ');
    assert!(serve("POST", &body, None, |_, _| Ok([0, 0])).is_ok());
    body.push(b' ');
    assert_eq!(
        serve("POST", &body, None, |_, _| unreachable!())
            .unwrap_err()
            .0,
        400
    );
    let names: Vec<_> = (0..1000).map(|i| format!("ks{i}")).collect();
    let checked = Mutex::new(Vec::new());
    serve(
        "POST",
        json!({"keyspaces":names}).to_string().as_bytes(),
        None,
        |_, name| {
            checked.lock().unwrap().push(name.to_owned());
            Ok([0, 0])
        },
    )
    .unwrap();
    assert_eq!(*checked.lock().unwrap(), names);
    let body = json!({"keyspaces":vec!["ks";1001]}).to_string();
    assert!(
        serve("POST", body.as_bytes(), None, |_, _| unreachable!())
            .unwrap_err()
            .1
            .contains("at most 1000")
    );
    let result = serve(
        "POST",
        br#"{"keyspaces":["ks2","unavailable","ks2","ks1"]}"#,
        None,
        |_, name| {
            if name == "unavailable" {
                Err("keyspace unavailable".into())
            } else {
                Ok([0, 0])
            }
        },
    )
    .unwrap();
    assert_eq!(
        result,
        json!({"keyspaces":[{"keyspace":"ks2","ddl_jobs":0,"import_jobs":0},
        {"keyspace":"unavailable","error":"keyspace unavailable"},{"keyspace":"ks1","ddl_jobs":0,"import_jobs":0}]})
    );
    let calls = AtomicUsize::new(0);
    let result = serve(
        "POST",
        br#"{"keyspaces":["a","b","c"]}"#,
        Some(&mut || calls.load(Ordering::SeqCst) > 0),
        |ctx, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(ctx
                .wait_backoff(Duration::from_secs(5))
                .unwrap_err()
                .to_string())
        },
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for row in result["keyspaces"].as_array().unwrap() {
        assert_eq!(row["error"], "context canceled");
        assert!(row.get("ddl_jobs").is_none() && row.get("import_jobs").is_none());
    }
}

#[test]
fn TestKeyspaceActiveJobsConcurrency() {
    let _guard = SERIAL.lock().unwrap();
    for (limit, want) in [
        (None, 1),
        (Some(0), 1),
        (Some(-2), 1),
        (Some(2), 2),
        (Some(100), 3),
    ] {
        let body = json!({"keyspaces":["a","b","c","d","e"],"concurrency":limit}).to_string();
        let current = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let (tx, rx) = mpsc::channel();
        let stop = Cancellation::default();
        std::thread::scope(|scope| {
            let active = scope.spawn(|| {
                serve_with_limit("POST", body.as_bytes(), None, 3, |_, _| {
                    let n = current.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    tx.send(()).unwrap();
                    let _ = stop.wait_backoff(Duration::from_secs(5));
                    current.fetch_sub(1, Ordering::SeqCst);
                    Ok([0, 0])
                })
            });
            for _ in 0..want {
                rx.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            assert_eq!(
                serve("POST", b"{}", None, |_, _| unreachable!())
                    .unwrap_err()
                    .0,
                400
            );
            assert_eq!(
                serve("POST", ONE, None, |_, _| unreachable!())
                    .unwrap_err()
                    .0,
                429
            );
            stop.cancel();
            active.join().unwrap().unwrap();
        });
        assert_eq!(peak.load(Ordering::SeqCst), want);
        assert_eq!(current.load(Ordering::SeqCst), 0);
    }
    // A response may remain unwritten while a later request owns admission.
    let first = serve("POST", ONE, None, |_, _| Ok([0, 0])).unwrap();
    serve("POST", ONE, None, |_, _| {
        assert!(!first.to_string().is_empty());
        assert_eq!(
            serve("POST", ONE, None, |_, _| unreachable!())
                .unwrap_err()
                .0,
            429
        );
        Ok([0, 0])
    })
    .unwrap();
    assert!(serve("POST", ONE, None, |_, _| Ok([0, 0])).is_ok());
}

#[test]
fn TestKeyspaceActiveJobsCounts() {
    let (domain, se) = CreateAnalyzeSession().unwrap();
    let pool = SystemSessionPool::new(domain.clone());
    let counts = || {
        pool.query_internal_counts(&Cancellation::default(), QUERIES)
            .unwrap()
    };
    assert_eq!(counts(), [0, 0]);
    use astersql_meta_model::group_3::{Job, JobState};
    let mut job = Job::default();
    job.id = 99999;
    job.tp = 3;
    job.state = JobState::Done;
    let data: String = job
        .encode(true)
        .unwrap()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    se.execute(&format!("insert into mysql.tidb_ddl_job(job_id,reorg,schema_ids,table_ids,job_meta,type,processing) values (99999,0,'1','1',X'{data}',1,0)")).unwrap();
    assert_eq!(counts(), [1, 0]);
    se.execute("delete from mysql.tidb_ddl_job where job_id=99999")
        .unwrap();
    assert_eq!(counts(), [0, 0]);
    for (status, want) in [
        ("pending", 1),
        ("running", 1),
        ("finished", 0),
        ("failed", 0),
        ("cancelled", 0),
    ] {
        se.execute(&format!("insert into mysql.tidb_import_jobs (table_schema,table_name,table_id,created_by,parameters,source_file_size,status,step) values ('test','t',1,'root','{{}}',0,'{status}','none')")).unwrap();
        assert_eq!(counts(), [0, want]);
        se.execute("delete from mysql.tidb_import_jobs").unwrap();
    }
    pool.close();
    domain.close();
}

#[test]
fn TestKeyspaceActiveJobsRuntimeCleanup() {
    let (domain, _se) = CreateAnalyzeSession().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let returned = events.clone();
    let destroyed = events.clone();
    let pool = SystemSessionPool::new_with_callbacks(
        domain.clone(),
        SystemSessionCallbacks {
            returned: Arc::new(move |_| returned.lock().unwrap().push("put")),
            destroyed: Arc::new(move |_| destroyed.lock().unwrap().push("destroy")),
            ..Default::default()
        },
    );
    let ctx = Cancellation::default();
    assert_eq!(pool.query_internal_counts(&ctx, QUERIES).unwrap(), [0, 0]);
    for queries in [
        ["select count(1) from mysql.missing_table", QUERIES[1]],
        [QUERIES[0], "select count(1) from mysql.missing_table"],
    ] {
        assert!(pool.query_internal_counts(&ctx, queries).is_err());
    }
    ctx.cancel();
    assert!(
        pool.query_internal_counts(&ctx, QUERIES)
            .unwrap_err()
            .contains("context canceled")
    );
    assert_eq!(
        *events.lock().unwrap(),
        ["put", "destroy", "destroy", "destroy"]
    );
    pool.close();
    assert!(
        pool.query_internal_counts(&Cancellation::default(), QUERIES)
            .is_err()
    );
    domain.close();
}
