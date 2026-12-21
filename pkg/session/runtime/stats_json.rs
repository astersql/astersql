// Copyright 2026 AsterSQL.

use astersql_domain::Domain;
use base64::Engine as _;

fn stats_histogram(ndv: i64, buckets: &[astersql_statistics_handle::Bucket]) -> serde_json::Value {
    let mut histogram = serde_json::json!({"ndv": ndv});
    if !buckets.is_empty() {
        histogram["buckets"] = serde_json::Value::Array(
            buckets
                .iter()
                .map(|bucket| {
                    let mut value = serde_json::json!({
                        "count": bucket.count,
                        "repeats": bucket.repeats,
                        "ndv": bucket.ndv,
                    });
                    if !bucket.lower.is_empty() {
                        value["lower_bound"] = serde_json::json!(
                            base64::engine::general_purpose::STANDARD.encode(&bucket.lower)
                        );
                    }
                    if !bucket.upper.is_empty() {
                        value["upper_bound"] = serde_json::json!(
                            base64::engine::general_purpose::STANDARD.encode(&bucket.upper)
                        );
                    }
                    value
                })
                .collect(),
        );
    }
    histogram
}

fn stats_sketch(top_n: &[(Vec<u8>, u64)]) -> Option<serde_json::Value> {
    (!top_n.is_empty()).then(|| {
        serde_json::json!({
            "top_n": top_n.iter().map(|(data, count)| serde_json::json!({
                "data": base64::engine::general_purpose::STANDARD.encode(data),
                "count": count,
            })).collect::<Vec<_>>(),
            "default_value": 0,
        })
    })
}

fn stats_fm_sketch(bytes: &[u8]) -> Result<Option<serde_json::Value>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let sketch = astersql_statistics::DecodeFMSketch(Some(bytes))
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "nonempty FM sketch decoded as absent".to_owned())?;
    let proto = astersql_statistics::FMSketchToProto(Some(&sketch));
    Ok(Some(serde_json::json!({
        "mask": proto.get_mask(),
        "hashset": proto.get_hashset(),
    })))
}

pub fn table_stats_json(domain: &Domain, database: &str, table: &str) -> Result<Vec<u8>, String> {
    let (_, info) = domain
        .stats_table(database, table)
        .ok_or_else(|| format!("statistics table {database}.{table} does not exist"))?;
    let mut partitions = serde_json::Map::new();
    if let Some(partition_info) = &info.Partition {
        for partition in &partition_info.Definitions {
            if domain
                .stats_context()
                .physical_stats(partition.ID)
                .is_some()
            {
                partitions.insert(
                    partition.Name.L.clone(),
                    physical_stats_json(domain, &info, database, table, partition.ID)?,
                );
            }
        }
        if domain.stats_context().physical_stats(info.ID).is_some() {
            partitions.insert(
                "global".to_owned(),
                physical_stats_json(domain, &info, database, table, info.ID)?,
            );
        }
        return serde_json::to_vec(&serde_json::json!({
            "columns": null,
            "indices": null,
            "database_name": database,
            "table_name": table,
            "partitions": partitions,
            "predicate_columns": null,
            "count": 0,
            "modify_count": 0,
            "version": 0,
            "is_historical_stats": false,
        }))
        .map_err(|error| error.to_string());
    }
    serde_json::to_vec(&physical_stats_json(
        domain, &info, database, table, info.ID,
    )?)
    .map_err(|error| error.to_string())
}

fn physical_stats_json(
    domain: &Domain,
    info: &astersql_meta_model::TableInfo,
    database: &str,
    table: &str,
    physical_id: i64,
) -> Result<serde_json::Value, String> {
    let stats = domain
        .stats_context()
        .physical_stats(physical_id)
        .ok_or_else(|| {
            format!("statistics for {database}.{table} physical ID {physical_id} are unavailable")
        })?;
    let mut columns = serde_json::Map::new();
    for column in &info.Columns {
        let Some(item) = stats.columns.get(&column.ID) else {
            continue;
        };
        let mut value = serde_json::json!({
            "histogram": stats_histogram(item.ndv, &item.buckets),
            "cm_sketch": null,
            "fm_sketch": null,
            "stats_ver": item.stats_version,
            "null_count": item.null_count,
            "tot_col_size": item.total_column_size,
            "last_update_version": item.version,
            "correlation": item.correlation,
        });
        if let Some(sketch) = stats_sketch(&item.top_n) {
            value["cm_sketch"] = sketch;
        }
        if let Some(sketch) = stats_fm_sketch(&item.fm_sketch)? {
            value["fm_sketch"] = sketch;
        }
        columns.insert(column.Name.L.clone(), value);
    }
    let mut indices = serde_json::Map::new();
    for index in &info.Indices {
        let Some(item) = stats.indexes.get(&index.ID) else {
            continue;
        };
        let mut value = serde_json::json!({
            "histogram": stats_histogram(item.ndv, &item.buckets),
            "cm_sketch": null,
            "fm_sketch": null,
            "stats_ver": item.stats_version,
            "null_count": item.null_count,
            "tot_col_size": item.total_column_size,
            "last_update_version": item.version,
            "correlation": item.correlation,
        });
        if let Some(sketch) = stats_sketch(&item.top_n) {
            value["cm_sketch"] = sketch;
        }
        indices.insert(index.Name.L.clone(), value);
    }
    Ok(serde_json::json!({
        "columns": columns,
        "indices": indices,
        "partitions": null,
        "database_name": database,
        "table_name": table,
        "predicate_columns": null,
        "count": stats.realtime_count,
        "modify_count": stats.modify_count,
        "version": stats.version,
        "is_historical_stats": false,
    }))
}
