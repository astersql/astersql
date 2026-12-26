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

//! MODIFY COLUMN conversion rules shared by submission, resume and publication.
use crate::modify_column::ModifyColumnError;
use astersql_meta_model::{
    ColumnInfo, TableInfo,
    group_3::{
        MODIFY_TYPE_INDEX_REORG as INDEX, MODIFY_TYPE_NO_REORG as META,
        MODIFY_TYPE_NO_REORG_WITH_CHECK as CHECK, MODIFY_TYPE_PRECHECK as PRECHECK,
        MODIFY_TYPE_REORG as REORG, ModifyColumnType as Change,
    },
};
use astersql_parser_mysql::{
    r#type as m,
    util::{GetDefaultFieldLengthAndDecimal, IsIntegerType},
};
use astersql_types::field::{IsBinaryStr, IsString, IsTypeBlob, IsTypeChar, IsTypeVarchar};
use astersql_util_collate::{CompatibleCollate, NewCollationEnabled};

pub fn convert_between_char_and_varchar(from: u8, to: u8) -> bool {
    IsTypeVarchar(from) && to == m::TypeString
        || from == m::TypeString && IsTypeVarchar(to) && NewCollationEnabled()
}

fn cross_type_supported(from: u8, to: u8) -> bool {
    use m::*;
    if from == TypeTiDBVectorFloat32 || to == TypeTiDBVectorFloat32 {
        return false;
    }
    let temporal = matches!(
        from,
        TypeDate | TypeDatetime | TypeTimestamp | TypeDuration | TypeYear
    );
    let fractional = matches!(from, TypeFloat | TypeDouble | TypeNewDecimal);
    let element_or_bit = matches!(from, TypeEnum | TypeSet | TypeBit);
    match to {
        TypeBit => !temporal && from != TypeJSON && !IsString(from),
        TypeEnum | TypeSet => !temporal && !fractional && !matches!(from, TypeJSON | TypeBit),
        TypeDate | TypeDatetime | TypeTimestamp => !element_or_bit && !fractional,
        TypeDuration => !element_or_bit,
        _ => true,
    }
}

pub fn analyze_modify_column(
    table: &TableInfo,
    old: &ColumnInfo,
    new: &ColumnInfo,
) -> Result<Change, String> {
    let change = classify(table, old, new);
    validate(old, new, change).map_err(|(_, reason)| reason)?;
    Ok(change)
}

pub(crate) fn validate(
    old: &ColumnInfo,
    new: &ColumnInfo,
    change: Change,
) -> Result<(), (ModifyColumnError, String)> {
    use ModifyColumnError::{PrimaryKey, UnsupportedCharsetChange, UnsupportedTypeChange};
    let (from, to) = (old.GetCharset(), new.GetCharset());
    if !astersql_parser_charset::charset::ValidCharsetAndCollation(to, new.GetCollate()) {
        return Err((
            UnsupportedCharsetChange,
            format!(
                "[ddl:1115]Unknown character set: '{to}', collation: '{}'",
                new.GetCollate()
            ),
        ));
    }
    if old.GetType() != new.GetType() && !cross_type_supported(old.GetType(), new.GetType()) {
        return Err((
            UnsupportedTypeChange,
            format!(
                "[ddl:8200]Unsupported modify column: change from original type {} to {} is currently unsupported yet",
                old.FieldType.CompactStr(),
                new.FieldType.CompactStr()
            ),
        ));
    }
    if from == "gbk" || to == "gbk" {
        if from != to {
            return Err((
                UnsupportedCharsetChange,
                format!("[ddl:8200]Unsupported DDL operation: modify charset from {from} to {to}"),
            ));
        }
        if old.GetCollate() != new.GetCollate() {
            return Err((
                UnsupportedCharsetChange,
                format!(
                    "[ddl:8200]Unsupported DDL operation: modify change collate from {} to {}",
                    old.GetCollate(),
                    new.GetCollate()
                ),
            ));
        }
    }
    if change != META && old.GetFlag() & m::PriKeyFlag != 0 {
        return Err((
            PrimaryKey,
            "[ddl:8200]Unsupported modify column: this column has primary key flag".into(),
        ));
    }
    Ok(())
}

fn integers(a: &ColumnInfo, b: &ColumnInfo) -> bool {
    IsIntegerType(a.GetType()) && IsIntegerType(b.GetType())
}
fn chars(a: &ColumnInfo, b: &ColumnInfo) -> bool {
    IsTypeChar(a.GetType()) && IsTypeChar(b.GetType())
}
fn nonbinary(a: &ColumnInfo, b: &ColumnInfo) -> bool {
    chars(a, b) && !IsBinaryStr(&a.FieldType) && !IsBinaryStr(&b.FieldType)
}
fn same_sign(a: &ColumnInfo, b: &ColumnInfo) -> bool {
    (a.GetFlag() ^ b.GetFlag()) & m::UnsignedFlag == 0
}
fn storage(tp: u8) -> bool {
    IsTypeChar(tp) || IsTypeVarchar(tp) || IsTypeBlob(tp)
}
pub(crate) fn byte_length(c: &ColumnInfo) -> bool {
    c.GetCharset() == "binary" || IsTypeBlob(c.GetType())
}
fn preserves(a: &ColumnInfo, b: &ColumnInfo) -> bool {
    same_sign(a, b)
        && (b.GetFlen() <= 0 || b.GetFlen() >= a.GetFlen() && b.GetDecimal() >= a.GetDecimal())
}
pub(crate) fn row_change(a: &ColumnInfo, b: &ColumnInfo) -> Change {
    let (x, y) = (a.GetType(), b.GetType());
    let elements = matches!(x, m::TypeEnum | m::TypeSet);
    if a.GetCharset() != b.GetCharset()
        && !elements
        && !(matches!(a.GetCharset(), "utf8" | "latin1") && b.GetCharset() == "utf8mb4")
    {
        return REORG;
    }
    if integers(a, b) {
        return if same_sign(a, b)
            && GetDefaultFieldLengthAndDecimal(y).0 >= GetDefaultFieldLengthAndDecimal(x).0
        {
            META
        } else {
            CHECK
        };
    }
    if storage(x) && storage(y) {
        if x == m::TypeString && y == x && IsBinaryStr(&a.FieldType) && IsBinaryStr(&b.FieldType) {
            return if a.GetFlen() == b.GetFlen() {
                META
            } else {
                REORG
            };
        }
        // Character count cannot bound a byte target unless every UTF-8 value fits.
        if !byte_length(a)
            && byte_length(b)
            && b.GetFlen() >= 0
            && (a.GetFlen() < 0 || a.GetFlen() > b.GetFlen() / 4)
        {
            return if a.GetCharset() == b.GetCharset() {
                CHECK
            } else {
                REORG
            };
        }
        if !(IsTypeVarchar(x) && y == m::TypeString) && preserves(a, b) {
            return META;
        }
        return if nonbinary(a, b) { CHECK } else { REORG };
    }
    if x != y {
        return REORG;
    }
    let compatible = match x {
        m::TypeNewDecimal => {
            same_sign(a, b) && a.GetFlen() == b.GetFlen() && a.GetDecimal() == b.GetDecimal()
        }
        m::TypeEnum | m::TypeSet => b.GetElems().starts_with(a.GetElems()),
        m::TypeTiDBVectorFloat32 => b.GetFlen() == -1 || a.GetFlen() == b.GetFlen(),
        _ => preserves(a, b),
    };
    if compatible { META } else { REORG }
}

pub(crate) fn index_change(a: &ColumnInfo, b: &ColumnInfo) -> bool {
    if integers(a, b) {
        return !same_sign(a, b);
    }
    storage(a.GetType())
        && storage(b.GetType())
        && (NewCollationEnabled() && !CompatibleCollate(a.GetCollate(), b.GetCollate())
            || astersql_types::metadata::NeedRestoredData(&a.FieldType)
                != astersql_types::metadata::NeedRestoredData(&b.FieldType))
}

pub(crate) fn classify(table: &TableInfo, a: &ColumnInfo, b: &ColumnInfo) -> Change {
    classify_indexed(
        a,
        b,
        table
            .Indices
            .iter()
            .any(|i| i.HasColumnInIndexColumns(table, a.ID)),
    )
}
pub(crate) fn classify_indexed(a: &ColumnInfo, b: &ColumnInfo, indexed: bool) -> Change {
    let row = row_change(a, b);
    if row == REORG || !indexed || !index_change(a, b) {
        return row;
    }
    if integers(a, b) || nonbinary(a, b) {
        INDEX
    } else {
        REORG
    }
}
pub fn is_meta_only_change(table: &TableInfo, a: &ColumnInfo, b: &ColumnInfo) -> bool {
    classify(table, a, b) == META
}

pub(crate) fn restrict(
    a: &ColumnInfo,
    b: &ColumnInfo,
    base: Change,
    legacy: bool,
    restricted: bool,
) -> Change {
    if base == META {
        return if a.GetFlag() & m::NotNullFlag == 0 && b.GetFlag() & m::NotNullFlag != 0 {
            CHECK
        } else {
            META
        };
    }
    if legacy
        || restricted
        || astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/ddl/disableLossyDDLOptimization",
        )
        || integers(a, b) && !same_sign(a, b)
        || chars(a, b) && !CompatibleCollate(a.GetCollate(), b.GetCollate())
    {
        return REORG;
    }
    base
}

pub(super) fn execution_type(
    table: &TableInfo,
    a: &ColumnInfo,
    b: &ColumnInfo,
    mode: u64,
    stored: Change,
    base: Change,
) -> Change {
    restrict(
        a,
        b,
        base,
        stored.0 == m::TypeNull,
        table.Partition.is_some()
            || table.TiFlashReplica.as_ref().is_some_and(|r| r.Count > 0)
            || !astersql_parser_mysql::r#const::SQLMode(mode as i64).HasStrictMode(),
    )
}

pub fn resolve_modify_column_type(
    table: &TableInfo,
    a: &ColumnInfo,
    b: &ColumnInfo,
    mode: u64,
    stored: Change,
) -> Result<Change, String> {
    let base = analyze_modify_column(table, a, b)?;
    let result = execution_type(table, a, b, mode, stored, base);
    Ok(
        if a.GetType() == m::TypeVarchar
            && b.GetType() == m::TypeString
            && matches!(result, CHECK | INDEX)
        {
            PRECHECK
        } else {
            result
        },
    )
}

pub(crate) fn after_precheck(
    table: &TableInfo,
    a: &ColumnInfo,
    b: &ColumnInfo,
    mode: u64,
    stored: Change,
) -> Change {
    execution_type(table, a, b, mode, stored, classify(table, a, b))
}
