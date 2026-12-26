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

use crate::{Error, EvalContext, types};

pub(crate) fn invalid(name: &str) -> Error {
    crate::expression_errors_kernel::errIncorrectArgs
        .GenWithStackByArgs(&[name.into()])
        .into()
}

pub(crate) fn partial(
    input: Vec<u8>,
    left: i64,
    right: i64,
    pad: &[u8],
    binary: bool,
) -> Result<Vec<u8>, Error> {
    fn replace<T: Copy>(
        mut data: Vec<T>,
        left: i64,
        right: i64,
        pad: &[T],
    ) -> Result<Vec<T>, Error> {
        if left < 0 || right < 0 || pad.len() != 1 {
            return Err(invalid("mask_partial"));
        }
        let len = data.len() as i64;
        if left < len && right < len && left < len - right {
            data[left as usize..(len - right) as usize].fill(pad[0]);
        }
        Ok(data)
    }
    if binary {
        return replace(input, left, right, pad);
    }
    let chars = String::from_utf8_lossy(&input).chars().collect();
    let pad: Vec<_> = String::from_utf8_lossy(pad).chars().collect();
    Ok(replace(chars, left, right, &pad)?
        .into_iter()
        .collect::<String>()
        .into_bytes())
}

pub(crate) fn date(
    ctx: &dyn EvalContext,
    input: types::Time,
    template: &str,
) -> Result<types::Time, Error> {
    let error = || invalid("mask_date");
    let mut parts = template.split('-');
    let mut component = |key: &str, original| {
        let part = parts.next().ok_or_else(error)?;
        if part == key {
            return Ok(original);
        }
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return Err(error());
        }
        part.parse::<i32>().map_err(|_| error())
    };
    let y = component("Y", input.Year())?;
    let m = component("M", input.Month())?;
    let d = component("D", input.Day())?;
    if parts.next().is_some() {
        return Err(error());
    }
    types_dependency::time::ParseTime(
        &ctx.TypeCtx(),
        &format!("{y:04}-{m:02}-{d:02}"),
        crate::mysql::TypeDate,
        0,
    )
    .map_err(|_| error())
}
