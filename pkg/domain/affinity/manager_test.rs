// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
// Copyright 2026 AsterSQL.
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

// PdManager 行为单测。
//
// 用可编排结果的 MockPdClient 验证：skip_exist_check 创建、冲突回退、
// 查询过滤、按查询串长度 / HTTP 错误回退到 get-all 等路径。

#![allow(non_snake_case)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use astersql_domain_affinity::manager::{
    AffinityError, AffinityGroupKeyRange, AffinityGroupState, BackgroundContext, Context,
    MAX_AFFINITY_GROUP_IDS_COUNT, MAX_AFFINITY_GROUP_IDS_QUERY_LEN, Manager, PdClient, PdManager,
    affinity_group_ids_escaped_query_len, is_pd_http_status_error,
};

static BACKGROUND_CONTEXT: BackgroundContext = BackgroundContext;

fn context() -> &'static dyn Context {
    &BACKGROUND_CONTEXT
}

/// 创建请求中的 Group id -> key ranges 映射别名。
type Groups = HashMap<String, Vec<AffinityGroupKeyRange>>;
/// Group 状态映射别名。
type States = HashMap<String, AffinityGroupState>;

#[derive(Default)]
/// 可记录调用并按队列返回预设结果的 PD Client Mock。
struct MockPdClient {
    delete_error: Mutex<Option<AffinityError>>,
    create_calls: Mutex<Vec<(Groups, bool)>>,
    get_calls: Mutex<Vec<Vec<String>>>,
    get_all_calls: Mutex<usize>,
    create_results: Mutex<VecDeque<Result<States, AffinityError>>>,
    get_results: Mutex<VecDeque<Result<States, AffinityError>>>,
    get_all_results: Mutex<VecDeque<Result<States, AffinityError>>>,
}

impl PdClient for MockPdClient {
    fn create_affinity_groups(
        &self,
        _ctx: &dyn Context,
        groups: &Groups,
        skip_exist_check: bool,
    ) -> Result<States, AffinityError> {
        self.create_calls
            .lock()
            .unwrap()
            .push((groups.clone(), skip_exist_check));
        self.create_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(groups.keys().map(|id| (id.clone(), state(id))).collect()))
    }

    fn batch_delete_affinity_groups(
        &self,
        _ctx: &dyn Context,
        _ids: &[String],
        _force: bool,
    ) -> Result<(), AffinityError> {
        assert!(_force);
        self.delete_error.lock().unwrap().take().map_or(Ok(()), Err)
    }

    fn get_affinity_groups(
        &self,
        _ctx: &dyn Context,
        ids: &[String],
    ) -> Result<States, AffinityError> {
        self.get_calls.lock().unwrap().push(ids.to_vec());
        self.get_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(HashMap::new()))
    }

    fn get_all_affinity_groups(&self, _ctx: &dyn Context) -> Result<States, AffinityError> {
        *self.get_all_calls.lock().unwrap() += 1;
        self.get_all_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(HashMap::new()))
    }
}

/// 构造仅含一个 range 的列表。
fn key_range(start: &[u8], end: &[u8]) -> Vec<AffinityGroupKeyRange> {
    vec![AffinityGroupKeyRange::new(start, end)]
}

/// 构造两个示例 Affinity Group。
fn two_groups() -> Groups {
    HashMap::from([
        ("g1".into(), key_range(b"a", b"b")),
        ("g2".into(), key_range(b"c", b"d")),
    ])
}

/// 构造 range_count 为 1 的 Group 状态。
fn state(id: &str) -> AffinityGroupState {
    AffinityGroupState::new(id, 1)
}

/// 构造带 HTTP 状态码的 PD API 错误（消息格式对齐生产路径）。
fn status_error(code: u16, text: &str) -> AffinityError {
    AffinityError::new(format!(
        "request pd http api failed with status: '{code} {text}', body: 'test'"
    ))
}

#[test]
/// 验证首次创建走 skip_exist_check=true，且不触发 get。
fn TestCreateAffinityGroupsIfNotExistsUseSkipExistCheck() {
    let client = Arc::new(MockPdClient::default());
    let manager = PdManager::new(client.clone());
    let groups = HashMap::from([("g1".into(), key_range(b"a", b"b"))]);

    manager
        .create_affinity_groups_if_not_exists(context(), &groups)
        .unwrap();

    assert_eq!(*client.create_calls.lock().unwrap(), vec![(groups, true)]);
    assert!(client.get_calls.lock().unwrap().is_empty());
}

#[test]
/// 验证 409 冲突时回退：仅创建尚不存在的 Group。
fn TestCreateAffinityGroupsIfNotExistsFallbackWhenSkipExistRejected() {
    let client = Arc::new(MockPdClient::default());
    client
        .create_results
        .lock()
        .unwrap()
        .push_back(Err(status_error(409, "Conflict")));
    client
        .get_results
        .lock()
        .unwrap()
        .push_back(Ok(HashMap::from([("g1".into(), state("g1"))])));
    let manager = PdManager::new(client.clone());
    let groups = two_groups();

    manager
        .create_affinity_groups_if_not_exists(context(), &groups)
        .unwrap();

    assert_eq!(
        *client.create_calls.lock().unwrap(),
        vec![
            (groups.clone(), true),
            (HashMap::from([("g2".into(), groups["g2"].clone())]), false),
        ]
    );
    assert_eq!(
        *client.get_calls.lock().unwrap(),
        vec![vec!["g1".to_string(), "g2".to_string()]]
    );
}

#[test]
fn TestCreateRejectsNonConflictErrors() {
    for error in [
        status_error(400, "Bad Request"),
        AffinityError::http_service("service error"),
        AffinityError::http_service(status_error(409, "Conflict").to_string()),
        AffinityError::new("wrapped status: '409 Conflict'"),
    ] {
        let client = Arc::new(MockPdClient::default());
        client
            .create_results
            .lock()
            .unwrap()
            .push_back(Err(error.clone()));
        assert_eq!(
            PdManager::new(client.clone())
                .create_affinity_groups_if_not_exists(context(), &two_groups()),
            Err(error)
        );
        assert!(client.get_calls.lock().unwrap().is_empty());
    }
}

#[test]
/// 验证非兼容性错误（如 500）不回退，直接返回。
fn TestCreateAffinityGroupsIfNotExistsDoNotFallbackForNonCompatibilityError() {
    let client = Arc::new(MockPdClient::default());
    let expected = status_error(500, "Internal Server Error");
    client
        .create_results
        .lock()
        .unwrap()
        .push_back(Err(expected.clone()));
    let manager = PdManager::new(client.clone());

    let actual = manager
        .create_affinity_groups_if_not_exists(
            context(),
            &HashMap::from([("g1".into(), key_range(b"a", b"b"))]),
        )
        .unwrap_err();

    assert_eq!(actual, expected);
    assert!(client.get_calls.lock().unwrap().is_empty());
}

#[test]
/// 验证直连 get 结果会按请求 ids 过滤。
fn TestGetAffinityGroupsFilterDirectResponse() {
    let client = Arc::new(MockPdClient::default());
    client
        .get_results
        .lock()
        .unwrap()
        .push_back(Ok(HashMap::from([
            ("g1".into(), state("g1")),
            ("g2".into(), state("g2")),
            ("g3".into(), state("g3")),
        ])));
    let manager = PdManager::new(client.clone());
    let ids = vec!["g1".into(), "g2".into()];

    let result = manager.get_affinity_groups(context(), &ids).unwrap();

    assert_eq!(result.len(), 2);
    assert!(result.contains_key("g1"));
    assert!(result.contains_key("g2"));
    assert!(!result.contains_key("g3"));
    assert_eq!(*client.get_calls.lock().unwrap(), vec![ids]);
}

#[test]
/// 验证编码后查询串过长时直接走 get-all，不调用按 ids 接口。
fn TestGetAffinityGroupsFallbackByEscapedQueryLen() {
    let client = Arc::new(MockPdClient::default());
    let id = "/".repeat(1365);
    client
        .get_all_results
        .lock()
        .unwrap()
        .push_back(Ok(HashMap::from([
            (id.clone(), state(&id)),
            ("other".into(), state("other")),
        ])));
    let manager = PdManager::new(client.clone());

    let result = manager
        .get_affinity_groups(context(), &["short".into(), id.clone()])
        .unwrap();

    assert_eq!(result, HashMap::from([(id.clone(), state(&id))]));
    assert!(client.get_calls.lock().unwrap().is_empty());
    assert_eq!(*client.get_all_calls.lock().unwrap(), 1);
}

#[test]
/// 验证旧 PD 返回 400 时回退到 get-all。
fn TestGetAffinityGroupsFallbackWhenIDsQueryUnsupported() {
    let client = Arc::new(MockPdClient::default());
    client
        .get_results
        .lock()
        .unwrap()
        .push_back(Err(status_error(400, "Bad Request")));
    client
        .get_all_results
        .lock()
        .unwrap()
        .push_back(Ok(HashMap::from([
            ("g1".into(), state("g1")),
            ("g2".into(), state("g2")),
        ])));
    let manager = PdManager::new(client.clone());

    let result = manager
        .get_affinity_groups(context(), &["g1".into()])
        .unwrap();

    assert_eq!(result, HashMap::from([("g1".into(), state("g1"))]));
    assert_eq!(*client.get_all_calls.lock().unwrap(), 1);
}

#[test]
/// 验证无状态码服务错误时查询也会回退到 get-all。
fn TestGetAffinityGroupsFallbackForHTTPServiceError() {
    let client = Arc::new(MockPdClient::default());
    client
        .get_results
        .lock()
        .unwrap()
        .push_back(Err(AffinityError::http_service("mock service error")));
    client
        .get_all_results
        .lock()
        .unwrap()
        .push_back(Ok(HashMap::from([
            ("g1".into(), state("g1")),
            ("g2".into(), state("g2")),
        ])));
    let manager = PdManager::new(client.clone());

    let result = manager
        .get_affinity_groups(context(), &["g1".into()])
        .unwrap();

    assert_eq!(result, HashMap::from([("g1".into(), state("g1"))]));
    assert_eq!(*client.get_all_calls.lock().unwrap(), 1);
}

#[test]
/// 验证 URL 编码查询长度边界与 Go 侧常量一致。
fn TestAffinityGroupIDsEscapedQueryLenBoundary() {
    assert_eq!(
        affinity_group_ids_escaped_query_len(&["/".repeat(1364)]),
        MAX_AFFINITY_GROUP_IDS_QUERY_LEN
    );
    assert_eq!(
        affinity_group_ids_escaped_query_len(&["/".repeat(1365)]),
        MAX_AFFINITY_GROUP_IDS_QUERY_LEN + 3
    );
}

fn states_for(ids: &[String]) -> States {
    ids.iter().map(|id| (id.clone(), state(id))).collect()
}

fn assert_batches(ids: Vec<String>, sizes: &[usize]) {
    let client = Arc::new(MockPdClient::default());
    let mut start = 0;
    let mut calls = Vec::new();
    for &size in sizes {
        let batch = &ids[start..start + size];
        assert!(batch.len() <= MAX_AFFINITY_GROUP_IDS_COUNT);
        assert!(affinity_group_ids_escaped_query_len(batch) <= MAX_AFFINITY_GROUP_IDS_QUERY_LEN);
        calls.push(batch.to_vec());
        client
            .get_results
            .lock()
            .unwrap()
            .push_back(Ok(states_for(batch)));
        start += size;
    }
    let manager = PdManager::new(client.clone());
    let original = ids.clone();
    assert_eq!(
        manager.get_affinity_groups(context(), &ids).unwrap(),
        states_for(&original)
    );
    assert_eq!(ids, original);
    assert_eq!(*client.get_calls.lock().unwrap(), calls);
    assert_eq!(*client.get_all_calls.lock().unwrap(), 0);
}

#[test]
fn TestGetAffinityGroupsBatches() {
    for (count, suffix, sizes) in [
        (250, String::new(), vec![100, 100, 50]),
        (30, "/".repeat(200), vec![6; 5]),
    ] {
        let mut ids: Vec<_> = (0..count).map(|i| format!("g{i:03}{suffix}")).collect();
        ids.extend_from_within(0..1);
        ids.push(ids[count - 1].clone());
        assert_batches(ids, &sizes);
    }
}

#[test]
fn TestGetAffinityGroupsBatchQueryBoundary() {
    assert_batches(vec!["/".repeat(1364), "other".into()], &[1, 1]);
}

#[test]
fn TestGetAffinityGroupsBatchesCompatibility() {
    let ids: Vec<_> = (0..250).map(|i| format!("g{i:03}")).collect();
    let expected = states_for(&ids);
    let mut all = expected.clone();
    all.insert("unrequested".into(), state("unrequested"));

    // PD may ignore ids even if its full response contains only requested groups.
    for response in [all.clone(), expected.clone()] {
        let client = Arc::new(MockPdClient::default());
        client.get_results.lock().unwrap().push_back(Ok(response));
        let manager = PdManager::new(client.clone());
        assert_eq!(
            manager.get_affinity_groups(context(), &ids).unwrap(),
            expected
        );
        assert_eq!(*client.get_calls.lock().unwrap(), vec![ids[..100].to_vec()]);
        assert_eq!(*client.get_all_calls.lock().unwrap(), 0);
    }

    for (error, fallback) in [
        (status_error(400, "Bad Request"), true),
        (AffinityError::new("context canceled"), false),
    ] {
        let client = Arc::new(MockPdClient::default());
        client
            .get_results
            .lock()
            .unwrap()
            .extend([Ok(states_for(&ids[..100])), Err(error.clone())]);
        client
            .get_all_results
            .lock()
            .unwrap()
            .push_back(Ok(all.clone()));
        let manager = PdManager::new(client.clone());
        let result = manager.get_affinity_groups(context(), &ids);
        if fallback {
            assert_eq!(result.unwrap(), expected);
        } else {
            assert_eq!(result.unwrap_err(), error);
        }
        assert_eq!(
            *client.get_calls.lock().unwrap(),
            vec![ids[..100].to_vec(), ids[100..200].to_vec()]
        );
        assert_eq!(*client.get_all_calls.lock().unwrap(), usize::from(fallback));
    }
}

#[test]
/// 验证 HTTP 状态错误只按状态码匹配，不依赖文案。
fn TestIsPDHTTPStatusErrorMatchByCodeOnly() {
    let err = AffinityError::new(
        "request pd http api failed with status: '400 UnknownText', body: 'test'",
    );
    assert!(is_pd_http_status_error(&err, 400));
    assert!(!is_pd_http_status_error(&err, 409));
}

#[test]
fn TestCreateAffinityGroupsIfNotExistsRejectsIncompleteResponse() {
    for invalid in [
        None,
        Some(AffinityGroupState::new("g2", 0)),
        Some(state("other")),
    ] {
        for fallback in [false, true] {
            let client = Arc::new(MockPdClient::default());
            let mut response = States::from([("g1".into(), state("g1"))]);
            if let Some(s) = invalid.clone() {
                response.insert("g2".into(), s);
            }
            if fallback {
                client
                    .create_results
                    .lock()
                    .unwrap()
                    .push_back(Err(status_error(409, "Conflict")));
                client
                    .get_results
                    .lock()
                    .unwrap()
                    .push_back(Ok(States::from([("g1".into(), state("g1"))])));
            }
            client
                .create_results
                .lock()
                .unwrap()
                .push_back(Ok(response));
            let err = PdManager::new(client)
                .create_affinity_groups_if_not_exists(context(), &two_groups())
                .unwrap_err();
            assert!(err.to_string().contains("g2"));
        }
    }
}

#[test]
fn TestCreateGroupsIfNotExistsRechecksBatchConflict() {
    for single in [false, true] {
        for visible in [false, true] {
            let client = Arc::new(MockPdClient::default());
            let mut groups = two_groups();
            if single {
                groups.remove("g1");
            }
            let mut ids: Vec<_> = groups.keys().cloned().collect();
            ids.sort();
            let mut stale = states_for(&ids);
            stale.get_mut("g2").unwrap().range_count = 0;
            for attempt in 0..4 {
                let conflict = Err(status_error(409, "Conflict"));
                client
                    .create_results
                    .lock()
                    .unwrap()
                    .extend([conflict.clone(), conflict]);
                let after = if visible && attempt == 3 {
                    states_for(&ids)
                } else {
                    stale.clone()
                };
                client
                    .get_results
                    .lock()
                    .unwrap()
                    .extend([Ok(stale.clone()), Ok(after)]);
            }
            let manager = PdManager::new(client.clone());
            let result = crate::retry_create(context(), || {
                manager.create_affinity_groups_if_not_exists(context(), &groups)
            });
            assert_eq!(result.is_ok(), visible);
            if let Err(err) = result {
                assert_eq!(err.status_code(), Some(409));
                assert_eq!(
                    std::error::Error::source(&err).unwrap().to_string(),
                    status_error(409, "Conflict").to_string()
                );
            }
            assert_eq!(*client.get_calls.lock().unwrap(), vec![ids; 8]);
            let calls = client.create_calls.lock().unwrap();
            assert_eq!(calls.len(), 8);
            for pair in calls.chunks_exact(2) {
                assert_eq!(pair[0], (groups.clone(), true));
                assert_eq!(
                    pair[1],
                    (Groups::from([("g2".into(), groups["g2"].clone())]), false)
                );
            }
        }
    }
}

#[test]
fn TestDeleteAffinityGroups() {
    for code in [404, 503] {
        let client = Arc::new(MockPdClient::default());
        *client.delete_error.lock().unwrap() = Some(status_error(code, "failed"));
        let result = PdManager::new(client).delete_affinity_groups(context(), &["g1".into()]);
        assert_eq!(result.is_ok(), code == 404);
    }
}

#[test]
fn TestAffinityGetPDHTTPNotFound() {
    let ids: Vec<_> = (0..201).map(|i| format!("g{i}")).collect();
    for first_ok in [false, true] {
        let client = Arc::new(MockPdClient::default());
        let partial = if first_ok {
            states_for(&ids[..2])
        } else {
            States::new()
        };
        if first_ok {
            client
                .get_results
                .lock()
                .unwrap()
                .push_back(Ok(partial.clone()));
        }
        client
            .get_results
            .lock()
            .unwrap()
            .push_back(Err(status_error(404, "missing")));
        client
            .get_all_results
            .lock()
            .unwrap()
            .push_back(Err(status_error(404, "missing")));
        assert_eq!(
            PdManager::new(client.clone())
                .get_affinity_groups(context(), &ids)
                .unwrap(),
            partial
        );
        assert_eq!(*client.get_all_calls.lock().unwrap(), 1);
    }
}

#[test]
fn conflict_retry_only_posts_remaining_groups() {
    let client = Arc::new(MockPdClient::default());
    let mut groups = two_groups();
    groups.insert("g3".into(), key_range(b"c", b"d"));
    let first = States::from([("g1".into(), state("g1"))]);
    let mut second = first.clone();
    second.insert("g2".into(), state("g2"));
    client
        .get_results
        .lock()
        .unwrap()
        .extend([Ok(first), Ok(second.clone()), Ok(second)]);
    client
        .create_results
        .lock()
        .unwrap()
        .extend((0..3).map(|_| Err(status_error(409, "Conflict"))));
    let manager = PdManager::new(client.clone());
    crate::retry_create(context(), || {
        manager.create_affinity_groups_if_not_exists(context(), &groups)
    })
    .unwrap();
    let calls = client.create_calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[1],
        (
            Groups::from([
                ("g2".into(), groups["g2"].clone()),
                ("g3".into(), groups["g3"].clone())
            ]),
            false
        )
    );
    assert_eq!(
        calls[3],
        (Groups::from([("g3".into(), groups["g3"].clone())]), false)
    );
}
