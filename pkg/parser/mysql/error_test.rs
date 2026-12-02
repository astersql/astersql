// Copyright 2026 AsterSQL.
// Copyright 2015 PingCAP, Inc.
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

// 对照 Go error_test：覆盖 NewErr / NewErrf 四种构造入口的 Error() 输出。

// 本文件对照 pkg/parser/mysql/error_test.go 迁移，保留 Go 测试结构与行为。

// test_sql_error 对应 Go 的 TestSQLError。
// 它覆盖已知错误码、未知错误码、格式化错误和普通错误四种构造入口，确保 Error() 都能返回可展示文本。
use astersql_errors::ErrorArg;

use crate::errcode::*;
use crate::error::{NewErr, NewErrf};

#[test]
fn test_sql_error() {
    // 自定义模板 + 已知错误码：仍能产出非空展示文本。
    let e = NewErrf(ErrNoDB, "no db error", &[], vec![]);
    assert!(!e.Error().is_empty());

    // 未知错误码 0：走默认 SQLSTATE，自定义消息。
    let e = NewErrf(0, "customized error", &[], vec![]);
    assert!(!e.Error().is_empty());

    // 默认模板：从 MySQLErrName 取 “No database selected”。
    let e = NewErr(ErrNoDB, vec![]);
    assert!(!e.Error().is_empty());

    let e = NewErr(0, vec!["customized error".into(), "<nil>".into()]);
    // Go 这里传入 nil 作为第二个变参；Rust 用 Go fmt.Sprint 对 nil 的文本保留相同语义。
    assert!(!e.Error().is_empty());
}

/// Go 的 `args ...any` 保留参数类型，`%d` 必须能接收整数而不能把字符串伪装成整数。
#[test]
fn test_sql_error_preserves_format_argument_types() {
    let numeric = NewErr(ErrWrongValueCountOnRow, vec![ErrorArg::from(7_i32)]);
    assert_eq!(
        numeric.Message,
        "Column count doesn't match value count at row 7"
    );

    let wrong_type = NewErr(ErrWrongValueCountOnRow, vec![ErrorArg::from("7")]);
    assert_eq!(
        wrong_type.Message,
        "Column count doesn't match value count at row %!d(string=7)"
    );
}

/// Go commit 7edadccc73e's GIS errors keep their exact SQLSTATE and client message.
#[test]
fn TestGISErrors() {
    let long = "abcdefghij".repeat(30);
    let cut = &long[..192];
    let cases: Vec<(u16, &str, Vec<ErrorArg>, String)> = vec![
        (ErrGISDifferentSRIDs, "HY000", vec!["st_distance".into(), 0_i32.into(), 4326_i32.into()], "Binary geometry function st_distance given two geometries of different srids: 0 and 4326, which should have been identical.".into()),
        (ErrGISInvalidData, "22023", vec!["st_astext".into()], "Invalid GIS data provided to function st_astext.".into()),
        (ErrStdOverflow, "HY000", vec!["INFINITY".into(), "st_distance_sphere".into()], "Overflow error: INFINITY in function st_distance_sphere.".into()),
        (ErrGISDataWrongEndianess, "HY000", vec![], "Geometry byte string must be little endian.".into()),
        (ErrInvalidGeoJSONMissingMember, "HY000", vec!["st_geomfromgeojson".into(), "coordinates".into()], "Invalid GeoJSON data provided to function st_geomfromgeojson: Missing required member 'coordinates'".into()),
        (ErrInvalidGeoJSONWrongType, "HY000", vec!["st_geomfromgeojson".into(), "type".into(), "string".into()], "Invalid GeoJSON data provided to function st_geomfromgeojson: Member 'type' must be of type 'string'".into()),
        (ErrInvalidGeoJSONUnspecified, "HY000", vec!["st_geomfromgeojson".into()], "Invalid GeoJSON data provided to function st_geomfromgeojson".into()),
        (ErrDimensionUnsupported, "HY000", vec!["st_geomfromgeojson".into(), 3_i32.into(), 2_i32.into()], "Unsupported number of coordinate dimensions in function st_geomfromgeojson: Found 3, expected 2".into()),
        (ErrUnexpectedGeometryType, "22S01", vec!["POINT".into(), "LINESTRING".into(), "st_x".into()], "POINT value is a geometry of unexpected type LINESTRING in st_x.".into()),
        (ErrInvalidOptionKey, "22023", vec![long.clone().into(), "st_geomfromtext".into()], format!("Invalid option key '{cut}' in function st_geomfromtext.")),
        (ErrInvalidOptionValue, "22023", vec![long.clone().into(), "axis-order".into(), "st_geomfromtext".into()], format!("Invalid value '{cut}' for option 'axis-order' in function 'st_geomfromtext'.")),
        (ErrInvalidOptionKeyValuePair, "22023", vec![long.clone().into(), "=".into(), "st_geomfromtext".into()], format!("The string '{cut}' is not a valid key = value pair in function st_geomfromtext.")),
        (ErrInvalidOptionStartCharacter, "22023", vec!["st_geomfromtext".into(), ",".into()], "The options argument in function st_geomfromtext starts with the invalid character ','.".into()),
        (ErrInvalidOptionEndCharacter, "22023", vec!["st_geomfromtext".into(), ",".into()], "The options argument in function st_geomfromtext ends with the invalid character ','.".into()),
        (ErrInvalidOptionCharacters, "22023", vec!["st_geomfromtext".into(), "==".into()], "The options argument in function st_geomfromtext contains the invalid character sequence '=='.".into()),
        (ErrDuplicateOptionKey, "22023", vec!["axis-order".into(), "st_geomfromtext".into()], "Duplicate option key 'axis-order' in function 'st_geomfromtext'.".into()),
        (ErrLongitudeOutOfRange, "22S02", vec![200.0_f64.into(), "st_geomfromtext".into(), (-180.0_f64).into(), 180.0_f64.into()], "Longitude 200.000000 is out of range in function st_geomfromtext. It must be within (-180.000000, 180.000000].".into()),
        (ErrLatitudeOutOfRange, "22S03", vec![100.0_f64.into(), "st_geomfromtext".into(), (-90.0_f64).into(), 90.0_f64.into()], "Latitude 100.000000 is out of range in function st_geomfromtext. It must be within [-90.000000, 90.000000].".into()),
        (ErrNotImplementedForGeographicSRS, "22S00", vec!["st_centroid".into(), "POLYGON".into()], "st_centroid(POLYGON) has not been implemented for geographic spatial reference systems.".into()),
        (ErrWrongSRIDForColumn, "HY000", vec!["g".into(), 0_i32.into(), 4326_i32.into()], "The SRID of the geometry does not match the SRID of the column 'g'. The SRID of the geometry is 0, but the SRID of the column is 4326. Consider changing the SRID of the geometry or the SRID property of the column.".into()),
        (ErrInvalidGeoJSONCRSNotTopLevel, "HY000", vec!["st_geomfromgeojson".into()], "Invalid GeoJSON data provided to function st_geomfromgeojson: Member 'crs' must be specified in the top level object.".into()),
        (ErrBadNullNotIgnored, "23000", vec!["g".into()], "Column 'g' cannot be null".into()),
        (ErrNotImplementedForCartesianSRS, "22S00", vec!["st_distance_sphere".into(), "LINESTRING, POINT".into()], "st_distance_sphere(LINESTRING, POINT) has not been implemented for Cartesian spatial reference systems.".into()),
        (ErrNonPositiveRadius, "22003", vec!["st_distance_sphere".into()], "Invalid radius provided to function st_distance_sphere: Radius must be greater than zero.".into()),
        (ErrSRSNotGeographic, "22S00", vec!["st_latitude".into(), 0_i32.into()], "Function st_latitude is only defined for geographic spatial reference systems, but one of its arguments is in SRID 0, which is not geographic.".into()),
        (ErrGeometryParamLongitudeOutOfRange, "22S02", vec!["st_distance".into(), 200.0_f64.into(), (-180.0_f64).into(), 180.0_f64.into()], "A parameter of function st_distance contains a geometry with longitude 200.000000, which is out of range. It must be within (-180.000000, 180.000000].".into()),
        (ErrGeometryParamLatitudeOutOfRange, "22S03", vec!["st_distance".into(), 200.0_f64.into(), (-90.0_f64).into(), 90.0_f64.into()], "A parameter of function st_distance contains a geometry with latitude 200.000000, which is out of range. It must be within [-90.000000, 90.000000].".into()),
    ];

    for (code, state, args, message) in cases {
        let error = NewErr(code, args);
        assert_eq!(error.State, state, "error {code}");
        assert_eq!(error.Message, message, "error {code}");
    }
}
