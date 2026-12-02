// Copyright 2026 AsterSQL.
// Copyright 2017 The Go-MySQL-Driver Authors. All rights reserved.
// Copyright 2026 PingCAP, Inc.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.
//
// Adapted from go-sql-driver/mysql v1.7.1, fields.go:
// https://github.com/go-sql-driver/mysql/blob/v1.7.1/fields.go

use schema_mysql::r#type as mysql;

/// Return the type name observed by a MySQL driver from normalized wire metadata.
pub(super) fn driver_database_type_name(tp: u8, unsigned: bool, binary: bool) -> &'static str {
    match tp {
        mysql::TypeBit => "BIT",
        mysql::TypeBlob => {
            if binary {
                "BLOB"
            } else {
                "TEXT"
            }
        }
        mysql::TypeTinyBlob => {
            if binary {
                "TINYBLOB"
            } else {
                "TINYTEXT"
            }
        }
        mysql::TypeMediumBlob => {
            if binary {
                "MEDIUMBLOB"
            } else {
                "MEDIUMTEXT"
            }
        }
        mysql::TypeLongBlob => {
            if binary {
                "LONGBLOB"
            } else {
                "LONGTEXT"
            }
        }
        mysql::TypeDate | mysql::TypeNewDate => "DATE",
        mysql::TypeDatetime => "DATETIME",
        mysql::TypeUnspecified | mysql::TypeNewDecimal => "DECIMAL",
        mysql::TypeDouble => "DOUBLE",
        mysql::TypeFloat => "FLOAT",
        mysql::TypeGeometry => "GEOMETRY",
        mysql::TypeInt24 => "MEDIUMINT",
        mysql::TypeJSON => "JSON",
        mysql::TypeLong if unsigned => "UNSIGNED INT",
        mysql::TypeLong => "INT",
        mysql::TypeLonglong if unsigned => "UNSIGNED BIGINT",
        mysql::TypeLonglong => "BIGINT",
        mysql::TypeNull => "NULL",
        mysql::TypeShort if unsigned => "UNSIGNED SMALLINT",
        mysql::TypeShort => "SMALLINT",
        mysql::TypeEnum => "ENUM",
        mysql::TypeSet => "SET",
        mysql::TypeString if binary => "BINARY",
        mysql::TypeString => "CHAR",
        mysql::TypeTimestamp => "TIMESTAMP",
        mysql::TypeDuration => "TIME",
        mysql::TypeTiny if unsigned => "UNSIGNED TINYINT",
        mysql::TypeTiny => "TINYINT",
        mysql::TypeVarchar | mysql::TypeVarString if binary => "VARBINARY",
        mysql::TypeVarchar | mysql::TypeVarString => "VARCHAR",
        mysql::TypeYear => "YEAR",
        _ => "",
    }
}
