// Copyright 2026 AsterSQL.

use super::*;
use astersql_meta_model::{ColumnInfo, IndexInfo, TableInfo};
use astersql_parser_mysql::{r#type as mysql, util::IsIntegerType};
use astersql_planner_core::find_best_task::{
    AccessPath, Datum as PlanDatum, IndexInfo as PlanIndex, Range,
};
use astersql_planner_core::indexmerge_path::{
    CollectFilters4MVIndexMutations, MULTI_VALUES_AND_MV_TP, MULTI_VALUES_OR_MV_TP,
    buildPartialPaths4MVIndex, checkAccessFilter4IdxCol,
};
use astersql_planner_core::task::Expression;
use astersql_types::datum::{Datum, NewIntDatum, NewUintDatum};

pub(super) enum MvIndexMergeChoice<'a> {
    Merge(MvIndexMergePlan<'a>),
    TableScan,
}

pub(super) struct MvIndexMergePlan<'a> {
    groups: Vec<MvScanGroup<'a>>,
    intersection: bool,
    probe_filters: Vec<&'a ast::ExprNode>,
    root_filters: Vec<&'a ast::ExprNode>,
    pub(super) ordered: bool,
}

struct MvScanGroup<'a> {
    index: &'a IndexInfo,
    scans: Vec<AccessPath>,
    build_filters: Vec<&'a ast::ExprNode>,
}

struct Candidate<'a> {
    group: MvScanGroup<'a>,
    used: HashSet<usize>,
    array_terms: HashSet<usize>,
    intersection: bool,
    ordered: bool,
}

fn unparen(mut expression: &ast::ExprNode) -> &ast::ExprNode {
    while let ast::ExprKind::Parentheses(inner) = &expression.Kind {
        expression = inner;
    }
    expression
}

fn column_name(expression: &ast::ExprNode) -> Option<&str> {
    match &unparen(expression).Kind {
        ast::ExprKind::Column(column) => Some(&column.Name.L),
        _ => None,
    }
}

fn constant_json(expression: &ast::ExprNode) -> Option<serde_json::Value> {
    match &unparen(expression).Kind {
        ast::ExprKind::Value(value) => match &value.Datum {
            ast::ValueDatum::Int64(value) => Some((*value).into()),
            ast::ValueDatum::Uint64(value) => Some((*value).into()),
            ast::ValueDatum::String(value) => Some(value.clone().into()),
            _ => None,
        },
        ast::ExprKind::Unary { Op, V } if Op == "-" => {
            constant_json(V)?.as_i64()?.checked_neg().map(Into::into)
        }
        ast::ExprKind::IntroducedValue { Value, .. } => Some(Value.clone().into()),
        _ => None,
    }
}

fn same_json_source(left: &ast::ExprNode, right: &ast::ExprNode) -> bool {
    match (&unparen(left).Kind, &unparen(right).Kind) {
        (ast::ExprKind::Column(left), ast::ExprKind::Column(right)) => left.Name.L == right.Name.L,
        (
            ast::ExprKind::Function {
                FnName: left_name,
                Args: left,
                ..
            },
            ast::ExprKind::Function {
                FnName: right_name,
                Args: right,
                ..
            },
        ) if left_name.L == "json_extract" && right_name.L == left_name.L => {
            matches!((left.as_slice(), right.as_slice()), ([a, pa], [b, pb])
                if same_json_source(a, b)
                    && constant_json(pa).zip(constant_json(pb)).is_some_and(|(pa, pb)| pa == pb))
        }
        _ => false,
    }
}

fn array_predicate<'a>(
    expression: &'a ast::ExprNode,
) -> Option<(&'static str, &'a ast::ExprNode, &'a ast::ExprNode)> {
    let expression = unparen(expression);
    match &expression.Kind {
        ast::ExprKind::Function { FnName, Args, .. } => {
            let [left, right] = Args.as_slice() else {
                return None;
            };
            match FnName.L.as_str() {
                "member of" | "member_of" => Some(("member-of", right, left)),
                "json_contains" => Some(("json-contains", left, right)),
                "json_overlaps" if constant_json(left).is_some() => {
                    Some(("json-overlaps", right, left))
                }
                "json_overlaps" => Some(("json-overlaps", left, right)),
                _ => None,
            }
        }
        ast::ExprKind::Binary { Op, L, R }
            if Op.eq_ignore_ascii_case("member of") || Op.eq_ignore_ascii_case("member_of") =>
        {
            Some(("member-of", R, L))
        }
        _ => None,
    }
}

/// The collector's compact protocol accepts SQL integer values and JSON strings.
/// Use the same element coercion as the index writer and decline conversions
/// that could make the key interval exclude a true match.
fn array_filter(
    expression: &ast::ExprNode,
    source: &ast::ExprNode,
    array_column: &ColumnInfo,
    offset: usize,
) -> Option<Expression> {
    let (operation, document, argument) = array_predicate(expression)?;
    if !same_json_source(document, source) {
        return None;
    }
    let literal = constant_json(argument)?;
    let values = if operation == "member-of" {
        vec![literal]
    } else {
        match serde_json::from_str::<serde_json::Value>(literal.as_str()?).ok()? {
            serde_json::Value::Array(items) => items,
            item => vec![item],
        }
    };
    if values.is_empty() {
        return None;
    }
    let field = array_column.FieldType.ArrayType();
    let encode = |value: &serde_json::Value| {
        if IsIntegerType(field.GetType()) {
            if mysql::HasUnsignedFlag(field.GetFlag()) {
                value.as_u64().map(|value| value.to_string())
            } else {
                value.as_i64().map(|value| value.to_string())
            }
        } else if matches!(
            field.GetType(),
            mysql::TypeString | mysql::TypeVarchar | mysql::TypeVarString
        ) {
            let value = value.as_str()?;
            (field.GetFlen() < 0 || value.chars().count() <= field.GetFlen() as usize)
                .then(|| serde_json::to_string(value).ok())
                .flatten()
                .filter(|quoted| !quoted.contains(','))
        } else {
            None
        }
    };
    let values = values.iter().map(encode).collect::<Option<Vec<_>>>()?;
    let payload = if operation == "member-of" {
        values[0].clone()
    } else {
        format!("[{}]", values.join(","))
    };
    Some(Expression {
        name: format!("{operation}:{payload}"),
        column: Some(offset),
        ..Default::default()
    })
}

fn comparison(operator: &str, reversed: bool) -> Option<&'static str> {
    match (operator, reversed) {
        ("=" | "==", _) => Some("eq"),
        (">", false) | ("<", true) => Some("gt"),
        (">=", false) | ("<=", true) => Some("ge"),
        ("<", false) | (">", true) => Some("lt"),
        ("<=", false) | (">=", true) => Some("le"),
        _ => None,
    }
}

fn scalar_filter(
    expression: &ast::ExprNode,
    table: &TableInfo,
    columns: &[usize],
) -> Option<Expression> {
    let (name, operation, values) = match &expression.Kind {
        ast::ExprKind::Binary { Op, L, R } => {
            if let Some(name) = column_name(L) {
                (name, comparison(Op, false)?, vec![R.as_ref()])
            } else {
                (column_name(R)?, comparison(Op, true)?, vec![L.as_ref()])
            }
        }
        ast::ExprKind::InList {
            Expr,
            List,
            Not: false,
            ..
        } if !List.is_empty() => (column_name(Expr)?, "in", List.iter().collect()),
        _ => return None,
    };
    let offset = columns
        .iter()
        .copied()
        .find(|&offset| table.Columns[offset].Name.L == name)?;
    let column = &table.Columns[offset];
    if column.FieldType.IsArray() {
        return None;
    }
    let integer = IsIntegerType(column.GetType());
    let real_integer_limit = match column.GetType() {
        mysql::TypeFloat => Some(1_u64 << 24),
        mysql::TypeDouble => Some(1_u64 << 53),
        _ => None,
    };
    let unsigned = mysql::HasUnsignedFlag(column.GetFlag());
    let values = values
        .into_iter()
        .map(|expression| {
            let value = constant_json(expression)?;
            if integer {
                return if unsigned {
                    value.as_u64().map(|value| value.to_string())
                } else {
                    value.as_i64().map(|value| value.to_string())
                };
            }
            if let Some(limit) = real_integer_limit {
                let value = value.as_i64()?;
                return (value.unsigned_abs() <= limit).then(|| value.to_string());
            }
            if !matches!(
                column.GetType(),
                mysql::TypeString | mysql::TypeVarchar | mysql::TypeVarString
            ) {
                return None;
            }
            let value = value.as_str()?;
            (column.GetFlen() < 0 || value.chars().count() <= column.GetFlen() as usize)
                .then(|| serde_json::to_string(value).ok())
                .flatten()
                .filter(|quoted| !quoted.contains(','))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Expression {
        name: format!("{operation}:{}", values.join(",")),
        column: Some(offset),
        ..Default::default()
    })
}

fn covered_column(index: &IndexInfo, table: &TableInfo, name: &str) -> bool {
    index.Columns.iter().any(|part| {
        relational_index_column(table, part).is_ok_and(|column| {
            column.Name.L == name
                && !column.FieldType.IsArray()
                && (part.Length < 0 || part.Length == column.GetFlen())
        })
    })
}

fn filter_columns_covered(
    index: &IndexInfo,
    table: &TableInfo,
    expression: &ast::ExprNode,
) -> bool {
    let covered =
        |expression| column_name(expression).is_some_and(|name| covered_column(index, table, name));
    match &expression.Kind {
        ast::ExprKind::Binary { Op, L, R } if comparison(Op, false).is_some() => {
            (covered(L) || constant_json(L).is_some()) && (covered(R) || constant_json(R).is_some())
        }
        ast::ExprKind::InList {
            Expr,
            List,
            Not: false,
            ..
        } => covered(Expr) && List.iter().all(|value| constant_json(value).is_some()),
        ast::ExprKind::Like {
            Expr,
            Pattern,
            IsLike: true,
            ..
        } => covered(Expr) && constant_json(Pattern).is_some(),
        _ => false,
    }
}

fn mv_index_plan<'a>(
    index: &'a IndexInfo,
    table: &TableInfo,
    terms: &[&'a ast::ExprNode],
    statement: &ast::SelectStmt,
) -> Option<Option<Candidate<'a>>> {
    let columns = index
        .Columns
        .iter()
        .map(|part| {
            let offset = usize::try_from(part.Offset).ok()?;
            table
                .Columns
                .get(offset)
                .filter(|_| !part.UseChangingType)?;
            Some(offset)
        })
        .collect::<Option<Vec<_>>>()?;
    let mut arrays = columns
        .iter()
        .copied()
        .filter(|&offset| table.Columns[offset].FieldType.IsArray());
    let array = arrays.next()?;
    if arrays.next().is_some() {
        return None;
    }
    let array_column = &table.Columns[array];
    let generated =
        crate::dml_runtime::ParseGeneratedExpr(&array_column.GeneratedExprString).ok()?;
    let ast::ExprKind::Cast { Expr: source, .. } = &generated.Kind else {
        return None;
    };
    let plan_index = PlanIndex {
        columns: columns.clone(),
        prefix_lengths: index
            .Columns
            .iter()
            .zip(&columns)
            .map(|(part, &offset)| {
                let width = table.Columns[offset].GetFlen();
                usize::try_from(part.Length)
                    .ok()
                    .filter(|_| part.Length != width)
            })
            .collect(),
        unique: index.Unique,
        global: index.Global,
        multi_valued: true,
        vector: false,
    };
    let mut string_points_or_ranges = HashSet::new();
    let filters = terms
        .iter()
        .enumerate()
        .map(|(position, expression)| {
            array_filter(expression, source, array_column, array)
                .or_else(|| {
                    let scalar = scalar_filter(expression, table, &columns)?;
                    let offset = scalar.column?;
                    // A single string condition needs no comparison between
                    // encoded literals in the compact collector. Let the KV
                    // codec apply the column's collation to that bound.
                    (IsIntegerType(table.Columns[offset].GetType())
                        || matches!(
                            table.Columns[offset].GetType(),
                            mysql::TypeFloat | mysql::TypeDouble
                        )
                        || string_points_or_ranges.insert(offset))
                    .then_some(scalar)
                })
                .unwrap_or_else(|| Expression {
                    name: format!("residual:{position}"),
                    ..Default::default()
                })
        })
        .collect::<Vec<_>>();
    if !filters.iter().any(|filter| filter.column == Some(array)) {
        return None;
    }
    let (mut access, _, slot, mut mutations) =
        CollectFilters4MVIndexMutations(&filters, &columns, &plan_index);
    let Some(slot) = slot else {
        return Some(None);
    };
    let kind = |filter: &Expression| checkAccessFilter4IdxCol(filter, Some(array)).1;
    // One intersection cannot represent an AND of several unions. Choose a
    // single safe union and leave the other predicates for row recheck.
    if mutations
        .iter()
        .any(|filter| kind(filter) == MULTI_VALUES_OR_MV_TP)
    {
        mutations.truncate(1);
    }
    let base = AccessPath {
        index: Some(plan_index),
        ..Default::default()
    };
    let mut scans = Vec::new();
    let mut used = HashSet::new();
    for mutation in mutations {
        let filter_kind = kind(&mutation);
        access[slot] = mutation;
        let Some(partials) = buildPartialPaths4MVIndex(&base, &access, &columns, filter_kind)
            .ok()
            .flatten()
        else {
            return Some(None);
        };
        used.extend(
            access
                .iter()
                .map(|filter| (filter.column, filter.name.clone())),
        );
        scans.extend(partials);
    }
    if scans.is_empty() {
        return Some(None);
    }
    let is_overlap = kind(&access[slot]) == MULTI_VALUES_OR_MV_TP;
    let intersection =
        !is_overlap && (scans.len() > 1 || kind(&access[slot]) == MULTI_VALUES_AND_MV_TP);
    let used = filters
        .iter()
        .enumerate()
        .filter(|(_, filter)| used.contains(&(filter.column, filter.name.clone())))
        .map(|(position, _)| position)
        .collect::<HashSet<_>>();
    let array_terms = used
        .iter()
        .copied()
        .filter(|&position| filters[position].column == Some(array))
        .collect();
    let ordered = scans.len() == 1
        && scans[0].ranges.len() == 1
        && columns.iter().position(|&offset| offset == array) == Some(0)
        && columns.get(1).is_some_and(|&offset| {
            let column = &table.Columns[offset];
            table.PKIsHandle
                && table
                    .GetPkColInfo()
                    .is_some_and(|primary| primary.ID == column.ID)
                && !mysql::HasUnsignedFlag(column.GetFlag())
                && matches!(statement.OrderBy.as_slice(), [item]
                    if !item.Desc && column_name(&item.Expr) == Some(column.Name.L.as_str()))
        });
    Some(Some(Candidate {
        group: MvScanGroup {
            index,
            scans,
            build_filters: Vec::new(),
        },
        used,
        array_terms,
        intersection,
        ordered,
    }))
}

pub(super) fn choose_mv_index_merge<'a>(
    table: &'a TableInfo,
    statement: &'a ast::SelectStmt,
    alias: &str,
) -> Option<MvIndexMergeChoice<'a>> {
    if table.GetPartitionInfo().is_some()
        || statement.lock_info.is_some()
        || statement.Distinct
        || !statement.GroupBy.is_empty()
        || statement.Having.is_some()
        || statement.Fields.Fields.iter().any(|field| {
            field.WildCard.is_none() && field.Expr.as_ref().and_then(column_name).is_none()
        })
    {
        return None;
    }
    let matches_table = |hint: &ast::TableOptimizerHint| {
        hint.Tables.is_empty() || hint.Tables.iter().any(|item| item.TableName.L == alias)
    };
    if statement
        .TableHints
        .iter()
        .any(|hint| hint.HintName.L == "no_index_merge" && matches_table(hint))
    {
        return None;
    }
    let hint = statement
        .TableHints
        .iter()
        .find(|hint| hint.HintName.L == "use_index_merge" && matches_table(hint))?;
    let mut terms = Vec::new();
    flatten_and(statement.Where.as_ref()?, &mut terms);
    let mut matched = false;
    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    for index in &table.Indices {
        if !index.MVIndex
            || index.Invisible
            || index.Global
            || !index.IsPublic()
            || index.HasCondition()
            || (!hint.Indexes.is_empty() && !hint.Indexes.iter().any(|name| name.L == index.Name.L))
        {
            continue;
        }
        let Some(candidate) = mv_index_plan(index, table, &terms, statement) else {
            continue;
        };
        matched = true;
        let Some(candidate) = candidate else { continue };
        let can_intersect =
            |candidate: &Candidate<'_>| candidate.intersection || candidate.group.scans.len() == 1;
        if candidates.iter().all(|previous| {
            can_intersect(previous)
                && can_intersect(&candidate)
                && previous.array_terms.is_disjoint(&candidate.array_terms)
        }) {
            candidates.push(candidate);
        }
    }
    let Some(first) = candidates.first() else {
        return matched.then_some(MvIndexMergeChoice::TableScan);
    };
    let ordered = candidates.len() == 1 && first.ordered;
    let intersection = candidates.len() > 1 || first.intersection;
    let mut probe_filters = Vec::new();
    let mut root_filters = Vec::new();
    for (position, term) in terms.into_iter().enumerate() {
        if candidates
            .iter()
            .any(|candidate| candidate.used.contains(&position))
        {
            if array_predicate(term).is_some_and(|(operation, _, _)| operation == "json-overlaps") {
                root_filters.push(term);
            }
        } else if let Some(candidate) = candidates
            .iter_mut()
            .find(|candidate| filter_columns_covered(candidate.group.index, table, term))
        {
            candidate.group.build_filters.push(term);
        } else {
            probe_filters.push(term);
        }
    }
    Some(MvIndexMergeChoice::Merge(MvIndexMergePlan {
        groups: candidates
            .into_iter()
            .map(|candidate| candidate.group)
            .collect(),
        intersection,
        probe_filters,
        root_filters,
        ordered,
    }))
}

fn range_datums(
    table: &TableInfo,
    index: &IndexInfo,
    values: &[PlanDatum],
    flags: astersql_types::Flags,
) -> SessionResult<Vec<Datum>> {
    values
        .iter()
        .zip(&index.Columns)
        .map(|(value, part)| {
            let column = relational_index_column(table, part)?;
            if column.FieldType.IsArray() {
                let json = match value {
                    PlanDatum::Int(value) => (*value).into(),
                    PlanDatum::UInt(value) => (*value).into(),
                    PlanDatum::Bytes(value) => serde_json::Value::String(
                        String::from_utf8(value.clone())
                            .map_err(|error| session_error("decode MV index literal", error))?,
                    ),
                    PlanDatum::Null => serde_json::Value::Null,
                };
                return multi_valued_index_datum(json, column);
            }
            Ok(match value {
                PlanDatum::Int(value)
                    if matches!(column.GetType(), mysql::TypeFloat | mysql::TypeDouble) =>
                {
                    runtime_value_to_datum(Some(&value.to_string()), column, flags)?
                }
                PlanDatum::Int(value) if mysql::HasUnsignedFlag(column.GetFlag()) => {
                    NewUintDatum(*value as u64)
                }
                PlanDatum::Int(value) => NewIntDatum(*value),
                PlanDatum::UInt(value) => NewUintDatum(*value),
                PlanDatum::Bytes(value) => {
                    let value = String::from_utf8(value.clone())
                        .map_err(|error| session_error("decode index string bound", error))?;
                    runtime_value_to_datum(Some(&value), column, flags)?
                }
                PlanDatum::Null => Datum::default(),
            })
        })
        .collect()
}

impl MvIndexMergePlan<'_> {
    pub(super) fn execution_access(
        &self,
        table: &TableInfo,
        flags: astersql_types::Flags,
    ) -> SessionResult<RelationalIndexMergeAccess> {
        let encode = |index: &IndexInfo, values: &[PlanDatum]| -> SessionResult<kv::Key> {
            let values = range_datums(table, index, values, flags)?;
            let encoded = astersql_tablecodec::codec::NewEncoder(
                astersql_tablecodec::collate::NewCollationEnabled(),
            )
            .EncodeKey(astersql_tablecodec::time::UTC, Vec::new(), values)
            .map_err(|error| session_error("encode multi-valued index bound", error))?;
            Ok(kv::Key(
                astersql_tablecodec::EncodeIndexSeekKey(table.ID, index.ID, Some(encoded)).0,
            ))
        };
        let branches = self
            .groups
            .iter()
            .flat_map(|group| group.scans.iter().map(|scan| (group.index, scan)))
            .map(|(index, scan)| {
                let mut ranges = scan
                    .ranges
                    .iter()
                    .map(|range| {
                        let mut low = encode(index, &range.low)?;
                        let mut high = encode(index, &range.high)?;
                        if range.low_exclusive {
                            low = low.PrefixNext();
                        }
                        if !range.high_exclusive {
                            high = high.PrefixNext();
                        }
                        Ok((low, high, false))
                    })
                    .collect::<SessionResult<Vec<_>>>()?;
                ranges.retain(|(low, high, _)| low.Cmp(high) < 0);
                ranges.sort_by(|left, right| left.0.Cmp(&right.0).cmp(&0));
                Ok(RelationalSecondaryIndexAccess {
                    covering: false,
                    logical_ranges: Vec::new(),
                    index: index.clone(),
                    ranges,
                })
            })
            .collect::<SessionResult<Vec<_>>>()?;
        Ok(RelationalIndexMergeAccess {
            branches,
            intersection: self.intersection,
            ordered_keyset: self.ordered,
        })
    }
}

struct ExplainNode {
    operator: &'static str,
    task: &'static str,
    access: String,
    info: String,
    children: Vec<Self>,
}

impl ExplainNode {
    fn new(operator: &'static str, task: &'static str, access: String, info: String) -> Self {
        Self {
            operator,
            task,
            access,
            info,
            children: Vec::new(),
        }
    }

    fn parent(
        operator: &'static str,
        task: &'static str,
        info: String,
        children: Vec<Self>,
    ) -> Self {
        Self {
            children,
            ..Self::new(operator, task, String::new(), info)
        }
    }

    fn rows(
        self,
        ancestors: &str,
        branch: &str,
        continuation: &str,
        output: &mut Vec<Vec<String>>,
    ) {
        output.push(vec![
            format!("{ancestors}{branch}{}", self.operator),
            self.task.into(),
            self.access,
            self.info,
        ]);
        let descendants = format!("{ancestors}{continuation}");
        let children = self.children.len();
        for (position, child) in self.children.into_iter().enumerate() {
            let (branch, continuation) = if position + 1 == children {
                ("└─", "  ")
            } else {
                ("├─", "│ ")
            };
            child.rows(&descendants, branch, continuation, output);
        }
    }

    fn recordset(self) -> ConcreteRecordSet {
        let mut rows = Vec::new();
        self.rows("", "", "", &mut rows);
        ConcreteRecordSet::new(
            ["id", "task", "access object", "operator info"]
                .map(str::to_owned)
                .to_vec(),
            rows,
        )
    }
}

fn qualifier(expression: &ast::ExprNode, table: &str) -> Option<String> {
    column_name(expression).map(|name| format!("{table}.{name}"))
}

fn filter_text(expression: &ast::ExprNode, table: &str) -> Option<String> {
    let expression = unparen(expression);
    let operand = |expr| {
        qualifier(expr, table).or_else(|| constant_json(expr).map(|value| value.to_string()))
    };
    if let Some((operation, document, argument)) = array_predicate(expression) {
        let document = operand(document).or_else(|| filter_text(document, table))?;
        let argument = operand(argument)?;
        return Some(match operation {
            "member-of" => format!("json_memberof(cast({argument}, json BINARY), {document})"),
            "json-contains" => format!("json_contains({document}, cast({argument}, json BINARY))"),
            "json-overlaps" => format!("json_overlaps({document}, cast({argument}, json BINARY))"),
            _ => return None,
        });
    }
    match &expression.Kind {
        ast::ExprKind::Binary { Op, L, R } => {
            let operator = comparison(Op, false)?;
            Some(format!("{operator}({}, {})", operand(L)?, operand(R)?))
        }
        ast::ExprKind::InList {
            Expr, List, Not, ..
        } => {
            let prefix = if *Not { "not(in" } else { "in" };
            let suffix = if *Not { "))" } else { ")" };
            let mut args = vec![operand(Expr)?];
            args.extend(List.iter().map(operand).collect::<Option<Vec<_>>>()?);
            Some(format!("{prefix}({}{suffix}", args.join(", ")))
        }
        ast::ExprKind::Function { FnName, Args, .. } => {
            let arguments = Args.iter().map(operand).collect::<Option<Vec<_>>>()?;
            Some(format!("{}({})", FnName.L, arguments.join(", ")))
        }
        ast::ExprKind::Like {
            Expr,
            Pattern,
            Not,
            Escape,
            IsLike: true,
            ..
        } => {
            let escape = Escape.as_bytes().first().copied().unwrap_or(b'\\');
            let call = format!("like({}, {}, {escape})", operand(Expr)?, operand(Pattern)?);
            Some(if *Not { format!("not({call})") } else { call })
        }
        _ => None,
    }
}

fn filters_text(filters: &[&ast::ExprNode], table: &str) -> Option<String> {
    let mut rendered = filters
        .iter()
        .map(|term| filter_text(term, table))
        .collect::<Option<Vec<_>>>()?;
    rendered.sort();
    Some(rendered.join(", "))
}

fn range_text(range: &Range) -> String {
    let key_part = |part: &PlanDatum| match part {
        PlanDatum::Null => "-inf".to_owned(),
        PlanDatum::Int(value) => value.to_string(),
        PlanDatum::UInt(value) => value.to_string(),
        PlanDatum::Bytes(value) => {
            serde_json::Value::String(String::from_utf8_lossy(value).into_owned()).to_string()
        }
    };
    let low = range.low.iter().map(key_part).collect::<Vec<_>>().join(" ");
    let mut high = range.high.iter().map(key_part).collect::<Vec<_>>();
    if high.len() < range.low.len() {
        high.push("+inf".into());
    }
    let open = if range.low_exclusive && range.low.last() != Some(&PlanDatum::Null) {
        '('
    } else {
        '['
    };
    let close = if range.high_exclusive { ')' } else { ']' };
    format!("{open}{low},{}{close}", high.join(" "))
}

fn index_description(index: &IndexInfo, table: &TableInfo) -> Option<String> {
    let columns = index
        .Columns
        .iter()
        .map(|part| {
            let column = relational_index_column(table, part).ok()?;
            let display = if column.FieldType.IsArray() {
                let generated = &column.GeneratedExprString;
                let expression = crate::dml_runtime::ParseGeneratedExpr(generated).ok()?;
                if let ast::ExprKind::Cast { Expr, .. } = &expression.Kind
                    && let ast::ExprKind::Function { FnName, Args, .. } = &unparen(Expr).Kind
                    && FnName.L == "json_extract"
                    && let [document, path] = Args.as_slice()
                    && let Some(name) = column_name(document)
                    && let Some(serde_json::Value::String(path)) = constant_json(path)
                    && let Some((_, cast)) = generated.rsplit_once(" as ")
                {
                    let name = name.replace('`', "``");
                    let path = path.replace('\'', "''");
                    let cast = cast.to_ascii_lowercase();
                    return Some(format!(
                        "cast(json_extract(`{name}`, _utf8mb4'{path}') as {cast}",
                    ));
                }
                generated.rsplit_once(" as ").map_or_else(
                    || generated.clone(),
                    |(source, target)| format!("{source} as {}", target.to_ascii_lowercase()),
                )
            } else {
                column.Name.L.clone()
            };
            Some(display)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!(
        "table:{}, index:{}({})",
        table.Name.L,
        index.Name.L,
        columns.join(", ")
    ))
}

pub(super) fn explain_mv_index_merge(
    choice: MvIndexMergeChoice<'_>,
    table: &TableInfo,
    statement: &ast::SelectStmt,
    database: &str,
    alias: &str,
) -> SessionResult<Option<ConcreteRecordSet>> {
    let qualified = format!("{database}.{alias}");
    let MvIndexMergeChoice::Merge(plan) = choice else {
        let mut filters = Vec::new();
        if !statement.OrderBy.is_empty() || statement.Limit.is_some() {
            return Ok(None);
        }
        flatten_and(
            statement
                .Where
                .as_ref()
                .expect("MV plan requires a predicate"),
            &mut filters,
        );
        let Some(filters) = filters_text(&filters, &qualified) else {
            return Ok(None);
        };
        let scan = ExplainNode::new(
            "TableFullScan",
            "cop[tikv]",
            format!("table:{}", table.Name.L),
            "keep order:false, stats:pseudo".into(),
        );
        let selection = ExplainNode::parent("Selection", "cop[tikv]", filters, vec![scan]);
        return Ok(Some(
            ExplainNode::parent(
                "TableReader",
                "root",
                "data:Selection".into(),
                vec![selection],
            )
            .recordset(),
        ));
    };
    let window = relational_limit_window(statement)?;
    if (!plan.ordered && !statement.OrderBy.is_empty()) || (!plan.ordered && window.is_some()) {
        return Ok(None);
    }
    let Some(probe_filter) = filters_text(&plan.probe_filters, &qualified) else {
        return Ok(None);
    };
    let Some(root_filter) = filters_text(&plan.root_filters, &qualified) else {
        return Ok(None);
    };
    let limit_info =
        window.map(|window| format!("offset:{}, count:{}", window.offset, window.count));
    let projection = statement
        .Fields
        .Fields
        .iter()
        .map(|field| {
            field
                .Expr
                .as_ref()
                .and_then(|expression| qualifier(expression, &qualified))
        })
        .collect::<Option<Vec<_>>>();
    let first = &plan.groups[0];
    let covering = projection.as_ref().is_some_and(|_| {
        statement.Fields.Fields.iter().all(|field| {
            field
                .Expr
                .as_ref()
                .and_then(column_name)
                .is_some_and(|name| covered_column(first.index, table, name))
        })
    }) && probe_filter.is_empty()
        && root_filter.is_empty()
        && plan.groups.len() == 1
        && first.scans.len() == 1
        && !plan.intersection;
    let mut branches = Vec::new();
    for group in &plan.groups {
        let Some(description) = index_description(group.index, table) else {
            return Ok(None);
        };
        let Some(build_filter) = filters_text(&group.build_filters, &qualified) else {
            return Ok(None);
        };
        for scan in &group.scans {
            let ranges = scan
                .ranges
                .iter()
                .map(range_text)
                .collect::<Vec<_>>()
                .join(", ");
            let mut branch = ExplainNode::new(
                if build_filter.is_empty() && limit_info.is_none() {
                    "IndexRangeScan(Build)"
                } else {
                    "IndexRangeScan"
                },
                "cop[tikv]",
                description.clone(),
                format!("range:{ranges}, keep order:{}, stats:pseudo", plan.ordered),
            );
            if !build_filter.is_empty() {
                branch = ExplainNode::parent(
                    "Selection(Build)",
                    "cop[tikv]",
                    build_filter.clone(),
                    vec![branch],
                );
            }
            if let Some(info) = &limit_info {
                branch =
                    ExplainNode::parent("Limit(Build)", "cop[tikv]", info.clone(), vec![branch]);
            }
            branches.push(branch);
        }
    }
    if !covering {
        let scan = ExplainNode::new(
            if probe_filter.is_empty() {
                "TableRowIDScan(Probe)"
            } else {
                "TableRowIDScan"
            },
            "cop[tikv]",
            format!("table:{}", table.Name.L),
            "keep order:false, stats:pseudo".into(),
        );
        branches.push(if probe_filter.is_empty() {
            scan
        } else {
            ExplainNode::parent("Selection(Probe)", "cop[tikv]", probe_filter, vec![scan])
        });
    }
    let mut info = if plan.intersection {
        "type: intersection"
    } else {
        "type: union"
    }
    .to_owned();
    if let Some(info_limit) = limit_info {
        info.push_str(&format!(", limit embedded({info_limit})"));
    }
    let mut root = ExplainNode::parent("IndexMerge", "root", info, branches);
    if !root_filter.is_empty() {
        root = ExplainNode::parent("Selection", "root", root_filter, vec![root]);
    }
    if let Some(projection) = projection {
        root = ExplainNode::parent("Projection", "root", projection.join(", "), vec![root]);
    }
    Ok(Some(root.recordset()))
}
