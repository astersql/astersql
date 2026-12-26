// Copyright 2026 AsterSQL.

// `autoanalyze` crate 入口。
//
// 导出自动分析作业管理、优先级队列调度和时间窗口解析。

#![allow(dead_code)]

/// 自动 ANALYZE 主实现模块（对应 Go `autoanalyze` 包）。
pub mod autoanalyze;

pub use autoanalyze::*;

#[cfg(test)]
#[path = "autoanalyze_test.rs"]
/// 自动 ANALYZE 纯逻辑与算法相关单元测试。
mod autoanalyze_test;
