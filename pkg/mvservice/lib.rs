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

pub mod backpressure;
#[cfg(test)]
mod commit_7e84fb645a_test;
pub mod consistenthash;
pub mod executor;
pub mod metrics_reporter;
pub mod server_maintainer;
pub mod service;
pub mod service_settings;
pub mod task_handler;
pub mod time_proxy;
pub mod utils;

#[cfg(test)]
mod mvservice_test;
#[cfg(test)]
mod task_handler_test;

#[cfg(test)]
mod service_helper_test;
