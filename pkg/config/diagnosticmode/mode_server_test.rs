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

#[derive(Debug, PartialEq, Eq)]
enum GroupError {
    Frameless,
    NotAllowlisted,
}

// Go's debug=1 profile prints the raw PCs in hex and may omit runtime.goexit
// from the rendered frames. Resolve each PC separately, including inline frames.
fn is_runtime_goexit_group(
    header: &str,
    resolve_pc: impl Fn(usize) -> &'static [&'static str],
) -> bool {
    let mut pcs = header.split_ascii_whitespace().skip(2).peekable();
    pcs.peek().is_some()
        && pcs.all(|field| {
            field
                .strip_prefix("0x")
                .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .and_then(|digits| usize::from_str_radix(digits, 16).ok())
                .is_some_and(|pc| matches!(resolve_pc(pc), ["runtime.goexit" | "runtime.goexit1"]))
        })
}

// The Go allowlist checks each group after validating its count and marker.
fn check_goroutine_group(
    group: &str,
    resolve_pc: impl Fn(usize) -> &'static [&'static str],
    allowed_functions: &[&str],
) -> Result<(), GroupError> {
    let header_and_frames = group.split_once('\n');
    let header = header_and_frames.map_or(group, |(header, _)| header);
    if is_runtime_goexit_group(header, resolve_pc) {
        return Ok(());
    }
    if header_and_frames.is_none() {
        return Err(GroupError::Frameless);
    }
    if allowed_functions
        .iter()
        .any(|function| group.contains(function))
    {
        Ok(())
    } else {
        Err(GroupError::NotAllowlisted)
    }
}

#[test]
fn test_assert_diagnostic_goroutine_allowlist_commit_7a158c6() {
    const LISTENER: &str = "server.(*Server).startNetworkListener";
    let resolve_pc = |pc| -> &'static [&'static str] {
        match pc {
            0x10 => &["runtime.goexit"],
            0x20 => &["runtime.goexit1"],
            0x30 => &["unexpected.worker"],
            0x40 => &[LISTENER],
            0x50 => &["runtime.goexit1", "runtime.goexit"],
            0x60 => &["runtime.goexit10"],
            _ => &[],
        }
    };
    let cases = [
        ("hidden goexit", "1 @ 0x10", Ok(())),
        (
            "visible goexit1 with hidden goexit",
            "2 @ 0x20 0x10\n#\t0x1f\truntime.goexit1+0x0\truntime/proc.go:0",
            Ok(()),
        ),
        ("frameless goexit1", "1 @ 0x20", Ok(())),
        (
            "mixed stack with an allowlisted listener",
            "1 @ 0x40 0x10\n#\t0x3f\tserver.(*Server).startNetworkListener+0x0",
            Ok(()),
        ),
        (
            "mixed stack with an unlisted worker",
            "1 @ 0x30 0x20 0x10\n#\t0x2f\tunexpected.worker+0x0\n#\t0x1f\truntime.goexit1+0x0",
            Err(GroupError::NotAllowlisted),
        ),
        (
            "visible goexit1 with an unresolved PC",
            "1 @ 0x20 0xff 0x10\n#\t0x1f\truntime.goexit1+0x0",
            Err(GroupError::NotAllowlisted),
        ),
        ("missing PCs", "1 @", Err(GroupError::Frameless)),
        ("malformed PC", "1 @ 0x10 0xzz", Err(GroupError::Frameless)),
        (
            "unexpected sign in a raw PC",
            "1 @ 0x+20",
            Err(GroupError::Frameless),
        ),
        (
            "more than one frame resolves for a PC",
            "1 @ 0x50",
            Err(GroupError::Frameless),
        ),
        ("similar symbol", "1 @ 0x60", Err(GroupError::Frameless)),
    ];
    for (case, group, expected) in cases {
        assert_eq!(
            check_goroutine_group(group, resolve_pc, &[LISTENER]),
            expected,
            "{case}"
        );
    }
}
