// Copyright 2026 AsterSQL.
// Copyright 2021 PingCAP, Inc.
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

// `caching_sha2` 散列校验与生成的单元测试，对照 Go `caching_sha2_test.go`。
//
// 覆盖正确/错误口令、过短哈希、摘要类型不兼容、迭代次数非法，
// 以及带随机盐的新哈希往返校验与盐字节约束。

use super::{
    CheckHashingPassword, NewHashPassword, Sha256Hash, check_hashing_password_bytes, hashCrypt,
    sha256_repeated_password_hash, sm3_repeated_password_hash,
};
use crate::parser::auth::tidb_sm3::Sm3Hash;
use crate::parser::mysql::r#const::{AuthCachingSha2Password, AuthTiDBSM3Password};
use crate::tidb_sm3_test::foobar_pwd_sm3_hash;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

struct AllocationCounter;

#[global_allocator]
static TEST_ALLOCATOR: AllocationCounter = AllocationCounter;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record_allocation(size: usize) {
    let _ = ALLOCATED.try_with(|allocated| {
        if let Some(total) = allocated.get() {
            allocated.set(Some(total.saturating_add(size)));
        }
    });
}

unsafe impl GlobalAlloc for AllocationCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn with_allocation_count<T>(f: impl FnOnce() -> T) -> (T, usize) {
    ALLOCATED.set(Some(0));
    let result = f();
    (result, ALLOCATED.replace(None).unwrap())
}

// foobarPwdSHA2Hash 对应 Go 包级变量；hex 解码错误在 Go 中被空白标识符忽略。
/// 预置的 `foobar` 口令对应 caching_sha2 认证字符串（与 Go 测试向量一致）。
static FOOBAR_PWD_SHA2_HASH: &[u8; 70] = &hex_literal::hex!(
    "24412430303524031A69251C34295C4B35167C7F1E5A7B63091349503974624D34504B5A424679354856336868686F52485A736E4A733368786E427575516C73446469496537"
);

// test_check_sha_password_good 对应 Go 的 TestCheckShaPasswordGood。
// 使用正确明文密码，期望 CheckHashingPassword 返回 true 且无错误。
/// 正确明文应匹配预置哈希。
#[test]
fn test_check_sha_password_good() {
    let pwd = "foobar";
    let matched = CheckHashingPassword(FOOBAR_PWD_SHA2_HASH, pwd, AuthCachingSha2Password).unwrap();
    assert!(matched);
}

// test_check_sha_password_bad 对应 Go 的 TestCheckShaPasswordBad。
// 哈希格式合法但明文不匹配，期望无错误且匹配结果为 false。
/// 明文错误时返回 Ok(false)，而非解析错误。
#[test]
fn test_check_sha_password_bad() {
    let pwd = "not_foobar";
    let pwhash = hex::decode(
        "24412430303524031A69251C34295C4B35167C7F1E5A7B63091349503974624D34504B5A424679354856336868686F52485A736E4A733368786E427575516C73446469496537",
    ).unwrap();
    let matched = CheckHashingPassword(&pwhash, pwd, AuthCachingSha2Password).unwrap();
    assert!(!matched);
}

// test_check_sha_password_short 对应 Go 的 TestCheckShaPasswordShort。
// 输入过短哈希，保留解析错误路径断言。
/// 过短输入应走解析失败路径。
#[test]
fn test_check_sha_password_short() {
    let pwd = "not_foobar";
    let pwhash = hex::decode("aaaaaaaa").unwrap();
    assert!(CheckHashingPassword(&pwhash, pwd, AuthCachingSha2Password).is_err());
}

// test_check_sha_password_digest_type_incompatible 对应 Go 的 TestCheckShaPasswordDigestTypeIncompatible。
// 修改 digest type 字节，期望 hashing password 解析阶段报错。
/// 摘要类型非 `A` 时解析报错。
#[test]
fn test_check_sha_password_digest_type_incompatible() {
    let pwd = "not_foobar";
    let pwhash = hex::decode(
        "24422430303524031A69251C34295C4B35167C7F1E5A7B63091349503974624D34504B5A424679354856336868686F52485A736E4A733368786E427575516C73446469496537",
    ).unwrap();
    assert!(CheckHashingPassword(&pwhash, pwd, AuthCachingSha2Password).is_err());
}

// test_check_sha_password_iterations_invalid 对应 Go 的 TestCheckShaPasswordIterationsInvalid。
// 修改迭代数字段，期望返回错误而不是误判密码。
/// 非法迭代次数字段应返回错误。
#[test]
fn test_check_sha_password_iterations_invalid() {
    let pwd = "not_foobar";
    let pwhash = hex::decode(
        "24412430304724031A69251C34295C4B35167C7F1E5A7B63091349503974624D34504B5A424679354856336868686F52485A736E4A733368786E427575516C73446469496537",
    ).unwrap();
    assert!(CheckHashingPassword(&pwhash, pwd, AuthCachingSha2Password).is_err());
}

// The output from NewHashPassword is not stable as the hash is based on the generated salt.
// This is why CheckHashingPassword is used here.
// test_new_sha2_password 对应 Go 的 TestNewSha2Password。
// 新哈希包含随机 salt，因此用 CheckHashingPassword 回验，并检查 ASCII/NUL 与分隔符结构。
/// 新生成哈希可回验，且盐字节满足 ASCII/非 NUL/`$` 分段约束。
#[test]
fn test_new_sha2_password() {
    let pwd = "testpwd";
    let pwhash = NewHashPassword(pwd, AuthCachingSha2Password);
    let matched = CheckHashingPassword(pwhash.as_bytes(), pwd, AuthCachingSha2Password).unwrap();
    assert!(matched);

    for byte in pwhash.bytes() {
        assert!(byte < 128u8);
        assert_ne!(byte, 0u8); // NUL
    }
    assert_eq!(pwhash.bytes().filter(|byte| *byte == b'$').count(), 3);
}

// benchmark_sha_password 对应 Go 的 BenchmarkShaPassword。
// Rust 保留循环形状，表达每轮重复校验同一 foobar 哈希的基准意图。
/// 基准体：重复校验同一 foobar 哈希（保留 Go 基准意图）。
#[test]
fn benchmark_sha_password_body() {
    let matched =
        CheckHashingPassword(FOOBAR_PWD_SHA2_HASH, "foobar", AuthCachingSha2Password).unwrap();
    assert!(matched);
}

#[test]
fn TestHashCryptCompatibility() {
    // Go 的固定向量均使用 1000 轮与相同的盐，口令含 NUL、UTF-8 和无效字节。
    let cases = [
        (
            0,
            "DNqfbUS3KF2i3eAp7mzNRoCNpPERpdYQN3rQulIHZjA",
            "QIhtDy6HqozOF2YkdnqZmKm/FimFA/YwhDlrZIhTh8/",
        ),
        (
            1,
            "mn.jPpkj5fgNLGBjhW02eOGU4FYNmuSVCJn4ZhLV6QD",
            "y7/yy2T1er.VDIWjHV4v2.hg1y8Trdwj63QnTaR5OJ6",
        ),
        (
            31,
            "IqMNZ9VR2Mr17N7dAiWB1Q2KvjaI/M2MK34R0CheMT/",
            "Q/b3t9dqfnq3qSkMsSIHyPaiauSh8YojAhu4sDKkpR6",
        ),
        (
            32,
            "H.6MH6ooQ5i/wfQExqCV86vdMMB5.aswRG6oa6oGS52",
            "noOsZ4CEqaBqJbWc4i3DhGF56KXtLShrQO1TKAspEE8",
        ),
        (
            33,
            "Hf2TH6ARa.mRB9YprCQvFcfehFH4zAhn5Jhc/TNgmhA",
            "yZzcfLx2tJrts8.l4kpzAoxLpwhTAh8AkA5/xMsS/36",
        ),
        (
            63,
            "w.7bA9.cpGMq8r.efwn6ks5nzIf3T9hwk7HOlKTiT4/",
            "ZALXIPD6tfilBSDbbS5xqq5tx9c.KAu8U.0Lme.DRp.",
        ),
        (
            64,
            "VFwC5AGFuEe.noCCbST3TEzXE7/ECfBvWfaCZxXu9J4",
            "QTmv3U9Of1BBXmCEtuwZq21GxVbiE61mVnRQ/IZJJ/3",
        ),
        (
            65,
            "VNi4DnJ3GgqbOaKSOOuSW8V9G1FTHxhq7niEXF7eVwC",
            "LaZxsx33EfYJ0LDjEB4HPHiQvf67ww87iWlwiZu1Ft/",
        ),
        (
            255,
            "hH6mCDzdkKSw.M6r62/nSrr6TNv95/Iy1cpxB5flIkC",
            "typDgvTgD6I2CIxUz4EamttedRN6/tA4boDZRbjNME6",
        ),
        (
            256,
            "cTMpT04nI.0hwMsiFiBsqI.IuTmZKakq3Sese5VBOB6",
            "Ho0PX1frZX9DCX/vUAb7JXE4z46VYcsiDW3zhRZyocC",
        ),
    ];
    for (length, sha2, sm3) in cases {
        let password: Vec<_> = b"\x00\xc3\xa9\xff"
            .iter()
            .copied()
            .cycle()
            .take(length)
            .collect();
        for (plugin, digest) in [(AuthCachingSha2Password, sha2), (AuthTiDBSM3Password, sm3)] {
            let stored = format!("$A$001$01234567890123456789{digest}");
            assert_eq!(
                check_hashing_password_bytes(stored.as_bytes(), &password, plugin),
                Ok(true),
                "{plugin}/{length}",
            );
        }
    }
}

#[test]
fn TestHashCryptAllocations() {
    type Hash = fn(&[u8]) -> Vec<u8>;
    let algorithms: [(&str, Hash, Hash); 2] = [
        (
            AuthCachingSha2Password,
            Sha256Hash,
            sha256_repeated_password_hash,
        ),
        (AuthTiDBSM3Password, Sm3Hash, sm3_repeated_password_hash),
    ];
    let salt = b"01234567890123456789";
    let mut over_budget = Vec::new();
    for (plugin, hash, hash_repeated_password) in algorithms {
        for length in [128, 512, 2048] {
            let password = vec![b'p'; length];
            // One round isolates password preparation.
            let (result, allocated) = with_allocation_count(|| {
                hashCrypt(&password, salt, 1, hash, hash_repeated_password)
            });
            assert!(!result.is_empty());
            eprintln!("{plugin}/{length}: {allocated} bytes allocated");
            let budget = 64 * 1024 + 64 * length;
            if allocated >= budget {
                over_budget.push((plugin, length, allocated, budget));
            }
        }
    }
    assert!(
        over_budget.is_empty(),
        "allocation budgets exceeded: {over_budget:?}"
    );
}

#[test]
fn TestHashingPasswordLength() {
    let algorithms = [
        (
            AuthCachingSha2Password,
            "$A$001$01234567890123456789Upag/MxAud6snDfLlZtpcfcUH6KrG49kq78PIQlaR77",
        ),
        (
            AuthTiDBSM3Password,
            "$A$001$01234567890123456789cSAm/xjpP6pWCxom0/CiaMY/jThLKK3miAlzMPJtu35",
        ),
    ];
    for (plugin, legacy) in algorithms {
        assert_eq!(
            CheckHashingPassword(legacy.as_bytes(), &"p".repeat(257), plugin),
            Ok(true)
        );
        for password in ["p".repeat(257), "界".repeat(86), "p".repeat(512)] {
            let stored = NewHashPassword(&password, plugin);
            assert!(!stored.is_empty(), "{plugin}");
            assert_eq!(
                CheckHashingPassword(stored.as_bytes(), &password, plugin),
                Ok(true)
            );
            // The byte limit cuts through the final UTF-8 character of the 258-byte password.
            assert_eq!(
                check_hashing_password_bytes(
                    stored.as_bytes(),
                    &password.as_bytes()[..256],
                    plugin
                ),
                Ok(false),
            );
        }
    }
}

#[test]
fn BenchmarkCheckHashingPassword() {
    let sm3 = foobar_pwd_sm3_hash();
    let algorithms = [
        (AuthCachingSha2Password, FOOBAR_PWD_SHA2_HASH.as_slice()),
        (AuthTiDBSM3Password, sm3.as_slice()),
    ];
    const ITERATIONS: usize = 3;
    for (plugin, stored) in algorithms {
        for length in [32, 512, 2048] {
            let password = "p".repeat(length);
            let start = Instant::now();
            let (_, allocated) = with_allocation_count(|| {
                for _ in 0..ITERATIONS {
                    assert_eq!(CheckHashingPassword(stored, &password, plugin), Ok(false));
                }
            });
            eprintln!(
                "{plugin}/{length}: {} ns/op, {} B/op",
                start.elapsed().as_nanos() / ITERATIONS as u128,
                allocated / ITERATIONS,
            );
        }
    }
}
