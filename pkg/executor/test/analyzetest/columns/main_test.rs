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

// 对应 `pkg/executor/test/analyzetest/columns/main_test.go` 的 `TestMain`。
//
// 初始化公共测试环境。

#![allow(non_snake_case)]

/// 对应 Go `TestMain`：公共初始化。
#[test]
fn TestMain() {
    // 公共测试夹具：域、store 等共享初始化。
    astersql_testkit_testsetup::SetupForCommonTest();
}
