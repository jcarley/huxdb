//! The data editor's SQL, built from a table's loaded source, the grid's
//! spec and its edits, in the connection's [`Dialect`]. Pure: names are
//! always quoted and values always bound. The one exception is the filter
//! bar's typed WHERE and ORDER BY (and custom conditions), which are the
//! user's SQL and run only in a read-only scope.

use std::collections::HashSet;

use super::model::{CellValue, DataColumn, DataSource, DataSpec, EditBatch, FilterNode, FilterOp, GroupOp};
use crate::sql::{Dialect, qualified, quote_ident};

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// The spec's typed text if there's any. It goes between newlines so that a
/// trailing `--` comment can't swallow the SQL generated after it.
fn typed(text: &Option<String>) -> Option<String> {
    text.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|t| format!("\n{t}\n"))
}

/// A column the filter or sort names, checked against the loaded `source`.
fn comparable_column<'a>(source: &'a DataSource, name: &str) -> Result<&'a DataColumn, String> {
    let column = find_column(source, name)?;
    if column.comparable {
        Ok(column)
    } else {
        Err(format!("Column \"{name}\" has type {}, which can't be compared.", column.type_name))
    }
}

fn find_column<'a>(source: &'a DataSource, name: &str) -> Result<&'a DataColumn, String> {
    source.columns.iter().find(|c| c.name == name).ok_or_else(|| format!("Column \"{name}\" no longer exists."))
}

/// The filter without its disabled nodes and the groups they leave empty, so
/// that a group of disabled conditions isn't `FALSE`. `None` if nothing is left.
fn prune(node: &FilterNode) -> Option<FilterNode> {
    match node {
        FilterNode::Group { disabled: true, .. } | FilterNode::Condition { disabled: true, .. } | FilterNode::Custom { disabled: true, .. } => None,
        FilterNode::Group { op, children, negated, disabled } => {
            let children: Vec<_> = children.iter().filter_map(prune).collect();
            (!children.is_empty()).then_some(FilterNode::Group { op: *op, children, negated: *negated, disabled: *disabled })
        }
        other => Some(other.clone()),
    }
}

/// Whether the spec narrows the rows at all.
pub fn filtered(spec: &DataSpec) -> bool {
    spec.filter.as_ref().and_then(prune).is_some() || typed(&spec.where_sql).is_some()
}

/// A LIKE pattern matching `value` literally, with `%` on the given sides.
fn like_pattern(value: &str, before: bool, after: bool) -> String {
    let mut pattern = String::with_capacity(value.len() + 2);
    if before {
        pattern.push('%');
    }
    for c in value.chars() {
        if matches!(c, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    if after {
        pattern.push('%');
    }
    pattern
}

fn parenthesized(negated: bool, sql: String) -> String {
    if negated { format!("NOT ({sql})") } else { format!("({sql})") }
}

/// A pruned filter as SQL, every value bound.
fn filter_sql(dialect: Dialect, node: &FilterNode, source: &DataSource, binds: &mut Vec<Option<String>>) -> Result<String, String> {
    match node {
        FilterNode::Group { op, children, negated, .. } => {
            let joiner = match op {
                GroupOp::And => " AND ",
                GroupOp::Or => " OR ",
            };
            let terms = children.iter().map(|c| filter_sql(dialect, c, source, binds)).collect::<Result<Vec<_>, _>>()?;
            Ok(parenthesized(*negated, terms.join(joiner)))
        }
        FilterNode::Condition { column, op, value, values, negated, .. } => {
            let sql = condition_sql(dialect, column, *op, value.as_deref(), values, source, binds)?;
            Ok(if *negated { parenthesized(true, sql) } else { sql })
        }
        FilterNode::Custom { sql, negated, .. } => {
            let text = typed(&Some(sql.clone())).ok_or("A custom filter condition is empty.")?;
            Ok(parenthesized(*negated, text))
        }
    }
}

fn condition_sql(
    dialect: Dialect,
    column: &str,
    op: FilterOp,
    value: Option<&str>,
    values: &[String],
    source: &DataSource,
    binds: &mut Vec<Option<String>>,
) -> Result<String, String> {
    let name = quote_ident(&find_column(source, column)?.name);
    let required = || value.ok_or_else(|| format!("The filter on column \"{column}\" has no value."));
    let (before, after) = match op {
        FilterOp::IsNull => return Ok(format!("{name} IS NULL")),
        FilterOp::IsNotNull => return Ok(format!("{name} IS NOT NULL")),
        FilterOp::IsEmpty => {
            let c = find_column(source, column)?;
            if !c.text_like {
                return Err(format!("Column \"{column}\" has type {}, which isn't text, so it can't be empty.", c.type_name));
            }
            return Ok(format!("{name} = ''"));
        }
        FilterOp::Contains => (true, true),
        FilterOp::BeginsWith => (false, true),
        FilterOp::EndsWith => (true, false),
        FilterOp::Between => {
            let c = comparable_column(source, column)?;
            let [low, high] = values else {
                return Err(format!("The filter on column \"{column}\" needs two values."));
            };
            if low.is_empty() || high.is_empty() {
                return Err(format!("The filter on column \"{column}\" needs two values."));
            }
            let low = compared(dialect, binds, Some(low.clone()), c);
            let high = compared(dialect, binds, Some(high.clone()), c);
            return Ok(format!("{name} BETWEEN {low} AND {high}"));
        }
        FilterOp::In => {
            let c = comparable_column(source, column)?;
            // The UI's list has a line per item, so blank lines mean nothing.
            let items: Vec<_> = values.iter().filter(|v| !v.is_empty()).map(|v| placeholder(dialect, binds, Some(v.clone()), &c.filter_type)).collect();
            if items.is_empty() {
                return Err(format!("The filter on column \"{column}\" has no values."));
            }
            return Ok(format!("{} IN ({})", equality_operand(dialect, &name, c), items.join(", ")));
        }
        FilterOp::Eq | FilterOp::Ne | FilterOp::Lt | FilterOp::Le | FilterOp::Gt | FilterOp::Ge => {
            let operator = match op {
                FilterOp::Eq => "=",
                FilterOp::Ne => "<>",
                FilterOp::Lt => "<",
                FilterOp::Le => "<=",
                FilterOp::Gt => ">",
                _ => ">=",
            };
            let c = comparable_column(source, column)?;
            let value = required()?.to_string();
            return Ok(if matches!(op, FilterOp::Eq | FilterOp::Ne) {
                format!("{} {operator} {}", equality_operand(dialect, &name, c), placeholder(dialect, binds, Some(value), &c.filter_type))
            } else {
                format!("{name} {operator} {}", compared(dialect, binds, Some(value), c))
            });
        }
    };
    // Text matching compares what the grid shows, whatever the column's type.
    let pattern = placeholder(dialect, binds, Some(like_pattern(required()?, before, after)), "text");
    Ok(match dialect {
        Dialect::Postgres => format!("{name}::text ILIKE {pattern}"),
        // Case-insensitive for ASCII letters only, as SQLite's LIKE is.
        Dialect::Sqlite => format!("CAST({name} AS TEXT) LIKE {pattern} ESCAPE '\\'"),
    })
}

/// The spec's ` WHERE …`, or nothing. Parentheses keep the typed part one
/// condition next to the structured filter.
fn where_clause(dialect: Dialect, source: &DataSource, spec: &DataSpec, binds: &mut Vec<Option<String>>) -> Result<String, String> {
    let mut terms = Vec::new();
    if let Some(filter) = spec.filter.as_ref().and_then(prune) {
        terms.push(filter_sql(dialect, &filter, source, binds)?);
    }
    if let Some(text) = typed(&spec.where_sql) {
        terms.push(format!("({text})"));
    }
    Ok(if terms.is_empty() { String::new() } else { format!(" WHERE {}", terms.join(" AND ")) })
}

/// The sort terms: the header's, the typed ones, and last the primary key (or
/// `tableoid, ctid` without one: `ctid` alone repeats across partitions),
/// because pages are only reliable in a unique order. The last term also
/// makes text that tries to end the ORDER BY a syntax error.
fn order_terms(dialect: Dialect, schema: &str, table: &str, source: &DataSource, spec: &DataSpec) -> Result<Vec<String>, String> {
    let target = qualified(schema, table);
    let mut terms = spec
        .sort
        .iter()
        .map(|key| {
            let name = quote_ident(&comparable_column(source, &key.column)?.name);
            Ok(format!("{target}.{name}{}", if key.descending { " DESC" } else { "" }))
        })
        .collect::<Result<Vec<_>, String>>()?;
    terms.extend(typed(&spec.order_sql));
    if source.primary_key.is_empty() {
        match dialect {
            Dialect::Postgres => terms.extend([format!("{target}.tableoid"), format!("{target}.ctid")]),
            // Without a key or a usable rowid name the table is read-only, and
            // SQLite's scan order is the only order there is.
            Dialect::Sqlite => {}
        }
    } else {
        terms.extend(source.primary_key.iter().map(|c| format!("{target}.{}", quote_ident(c))));
    }
    // A SQLite key that may hold NULL ties; the rowid doesn't. (Without a
    // key, `primary_key` is already the rowid.)
    if let Some(row_id) = &source.row_id
        && !source.primary_key.contains(row_id)
    {
        terms.push(format!("{target}.{}", quote_ident(row_id)));
    }
    Ok(terms)
}

/// `SELECT` of one page and its binds, every column as text. Filtering and
/// sorting happen in a subquery that keeps the columns' real types: at the
/// top level `ORDER BY age` or `ORDER BY 1` would sort the text output.
pub fn select_page_sql(
    dialect: Dialect,
    schema: &str,
    table: &str,
    source: &DataSource,
    spec: &DataSpec,
    offset: u64,
    limit: u64,
) -> Result<(String, Vec<Option<String>>), String> {
    let target = qualified(schema, table);
    let columns: Vec<_> = source
        .columns
        .iter()
        .map(|c| {
            let q = format!("q.{}", quote_ident(&c.name));
            match dialect {
                Dialect::Postgres => format!("{q}::text"),
                // A BLOB shows as its size; it isn't text and is never edited.
                Dialect::Sqlite => format!("CASE typeof({q}) WHEN 'blob' THEN '(BLOB, ' || length({q}) || ' bytes)' ELSE CAST({q} AS TEXT) END"),
            }
        })
        .collect();
    let mut columns = columns;
    let mut selected = "*".to_string();
    if let Some(row_id) = &source.row_id {
        // `*` leaves the rowid out; it comes last, after the table's columns.
        selected = format!("*, {target}.{}", quote_ident(row_id));
        columns.push(format!("CAST(q.{} AS TEXT)", quote_ident(row_id)));
    }
    let mut binds = Vec::new();
    let filter = where_clause(dialect, source, spec, &mut binds)?;
    let order = order_terms(dialect, schema, table, source, spec)?;
    let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
    let sql = format!("SELECT {} FROM (SELECT {selected} FROM {target}{filter}{order} LIMIT {limit} OFFSET {offset}) q", columns.join(", "));
    Ok((sql, binds))
}

/// `SELECT count(*)` of the rows the spec selects, and its binds.
pub fn count_sql(dialect: Dialect, schema: &str, table: &str, source: &DataSource, spec: &DataSpec) -> Result<(String, Vec<Option<String>>), String> {
    let mut binds = Vec::new();
    let mut filter = where_clause(dialect, source, spec, &mut binds)?;
    if dialect == Dialect::Sqlite && filter.is_empty() {
        // A bare count(*) is one opcode that a progress handler can't stop.
        filter = " WHERE 1".into();
    }
    Ok((format!("SELECT count(*) FROM {}{filter}", qualified(schema, table)), binds))
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// One statement of an edit batch with its bound values.
#[derive(Debug, PartialEq)]
pub struct Statement {
    pub sql: String,
    pub binds: Vec<Option<String>>,
    /// Must change exactly one row (an UPDATE or DELETE by primary key).
    pub single_row: bool,
}

/// A placeholder for a bind. PostgreSQL's is `$n::type`: the cast makes it
/// convert the text the way it would a literal.
fn placeholder(dialect: Dialect, binds: &mut Vec<Option<String>>, value: Option<String>, type_name: &str) -> String {
    binds.push(value);
    match dialect {
        Dialect::Postgres => format!("${}::{type_name}", binds.len()),
        // SQLite converts a bound text value by the column's affinity when it
        // compares or stores it, so there is nothing to cast to.
        Dialect::Sqlite => format!("?{}", binds.len()),
    }
}

/// A value to store in, or order against, column `c`. For SQLite's untyped
/// columns, text that reads back as itself as an integer or a real becomes
/// that number (as a numeric column would store it); anything else stays text.
fn stored(dialect: Dialect, binds: &mut Vec<Option<String>>, value: Option<String>, c: &DataColumn) -> String {
    let p = placeholder(dialect, binds, value, &c.type_name);
    if dialect == Dialect::Sqlite && c.untyped {
        format!(
            "CASE WHEN CAST(CAST({p} AS INTEGER) AS TEXT) = {p} THEN CAST({p} AS INTEGER) \
             WHEN CAST(CAST({p} AS REAL) AS TEXT) = {p} THEN CAST({p} AS REAL) ELSE {p} END"
        )
    } else {
        p
    }
}

/// A value an ordering filter (`<`, between) compares column `c` with.
fn compared(dialect: Dialect, binds: &mut Vec<Option<String>>, value: Option<String>, c: &DataColumn) -> String {
    match dialect {
        Dialect::Postgres => placeholder(dialect, binds, value, &c.filter_type),
        Dialect::Sqlite => stored(dialect, binds, value, c),
    }
}

/// The column's side of an equality with a bound text value: an untyped
/// SQLite column is compared as the text the grid shows.
fn equality_operand(dialect: Dialect, name: &str, c: &DataColumn) -> String {
    if dialect == Dialect::Sqlite && c.untyped { format!("CAST({name} AS TEXT)") } else { name.to_string() }
}

/// Turns a batch into statements: deletes, then updates, then inserts (so a
/// key freed by a delete can be reused). Every column is checked against
/// `source`, so the batch can't name anything else.
pub fn build_statements(dialect: Dialect, schema: &str, table: &str, source: &DataSource, batch: &EditBatch) -> Result<Vec<Statement>, String> {
    if let Some(reason) = &source.read_only {
        return Err(reason.clone());
    }
    let target = qualified(schema, table);
    let column = |name: &str| -> Result<&DataColumn, String> {
        let c = find_column(source, name)?;
        match &c.read_only {
            Some(reason) => Err(format!("Column \"{name}\" can't be edited: {reason}.")),
            None => Ok(c),
        }
    };
    let key_columns: Vec<&DataColumn> = match &source.row_id {
        Some(_) => Vec::new(),
        None => source.primary_key.iter().map(|k| find_column(source, k)).collect::<Result<_, _>>()?,
    };
    let where_key = |binds: &mut Vec<Option<String>>, key: &[String]| -> Result<String, String> {
        if let Some(row_id) = &source.row_id {
            let [value] = key else {
                return Err("A row's key doesn't match the table's.".into());
            };
            return Ok(format!("{} = {}", quote_ident(row_id), placeholder(dialect, binds, Some(value.clone()), "")));
        }
        if key.len() != key_columns.len() {
            return Err("A row's primary key doesn't match the table's.".into());
        }
        let terms: Vec<_> = key_columns
            .iter()
            .zip(key)
            .map(|(c, v)| {
                let name = quote_ident(&c.name);
                format!("{} = {}", equality_operand(dialect, &name, c), placeholder(dialect, binds, Some(v.clone()), &c.type_name))
            })
            .collect();
        Ok(terms.join(" AND "))
    };
    let distinct = |values: &[CellValue]| -> Result<(), String> {
        let mut seen = HashSet::new();
        match values.iter().find(|v| !seen.insert(v.column.as_str())) {
            Some(v) => Err(format!("Column \"{}\" is set twice.", v.column)),
            None => Ok(()),
        }
    };

    let mut statements = Vec::new();
    for key in &batch.deletes {
        let mut binds = Vec::new();
        let sql = format!("DELETE FROM {target} WHERE {}", where_key(&mut binds, key)?);
        statements.push(Statement { sql, binds, single_row: true });
    }
    for update in batch.updates.iter().filter(|u| !u.values.is_empty()) {
        distinct(&update.values)?;
        let mut binds = Vec::new();
        let sets = update
            .values
            .iter()
            .map(|v| {
                let c = column(&v.column)?;
                Ok(format!("{} = {}", quote_ident(&c.name), stored(dialect, &mut binds, v.value.clone(), c)))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let sql = format!("UPDATE {target} SET {} WHERE {}", sets.join(", "), where_key(&mut binds, &update.key)?);
        statements.push(Statement { sql, binds, single_row: true });
    }
    for values in &batch.inserts {
        distinct(values)?;
        let mut binds = Vec::new();
        let sql = if values.is_empty() {
            format!("INSERT INTO {target} DEFAULT VALUES")
        } else {
            let (names, placeholders): (Vec<_>, Vec<_>) = values
                .iter()
                .map(|v| {
                    let c = column(&v.column)?;
                    Ok((quote_ident(&c.name), stored(dialect, &mut binds, v.value.clone(), c)))
                })
                .collect::<Result<Vec<_>, String>>()?
                .into_iter()
                .unzip();
            format!("INSERT INTO {target} ({}) VALUES ({})", names.join(", "), placeholders.join(", "))
        };
        statements.push(Statement { sql, binds, single_row: false });
    }
    Ok(statements)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const PG: Dialect = Dialect::Postgres;
    use crate::editor::model::{RowUpdate, SortKey};

    fn col(name: &str, type_name: &str) -> DataColumn {
        DataColumn {
            name: name.into(),
            type_name: type_name.into(),
            nullable: true,
            has_default: false,
            read_only: None,
            comparable: true,
            filter_type: type_name.split('(').next().unwrap().into(),
            text_like: false,
            untyped: false,
        }
    }

    fn source() -> DataSource {
        DataSource {
            columns: vec![
                col("id", "integer"),
                DataColumn { text_like: true, ..col("Name", "character varying(20)") },
                DataColumn { read_only: Some("Generated column".into()), ..col("total", "numeric") },
            ],
            primary_key: vec!["id".into()],
            read_only: None,
            row_id: None,
        }
    }

    pub(crate) fn cell(column: &str, value: Option<&str>) -> CellValue {
        CellValue { column: column.into(), value: value.map(String::from) }
    }

    #[test]
    fn selects_a_page_as_text_in_key_order() {
        let page = |source: &DataSource| select_page_sql(PG, "public", "items", source, &DataSpec::default(), 2000, 1000).unwrap();
        assert_eq!(
            page(&source()),
            (
                r#"SELECT q."id"::text, q."Name"::text, q."total"::text FROM (SELECT * FROM "public"."items" ORDER BY "public"."items"."id" LIMIT 1000 OFFSET 2000) q"#.to_string(),
                vec![]
            )
        );
        let keyless = DataSource { primary_key: vec![], ..source() };
        assert!(page(&keyless).0.ends_with(r#"ORDER BY "public"."items".tableoid, "public"."items".ctid LIMIT 1000 OFFSET 2000) q"#));
    }

    pub(crate) fn condition(column: &str, op: FilterOp, value: Option<&str>) -> FilterNode {
        FilterNode::Condition { column: column.into(), op, value: value.map(String::from), values: vec![], negated: false, disabled: false }
    }

    pub(crate) fn list(column: &str, op: FilterOp, values: &[&str]) -> FilterNode {
        FilterNode::Condition { column: column.into(), op, value: None, values: values.iter().map(|v| v.to_string()).collect(), negated: false, disabled: false }
    }

    pub(crate) fn group(op: GroupOp, children: Vec<FilterNode>) -> FilterNode {
        FilterNode::Group { op, children, negated: false, disabled: false }
    }

    pub(crate) fn custom(sql: &str) -> FilterNode {
        FilterNode::Custom { sql: sql.into(), negated: false, disabled: false }
    }

    fn set_flags(node: FilterNode, negate: bool, disable: bool) -> FilterNode {
        match node {
            FilterNode::Group { op, children, .. } => FilterNode::Group { op, children, negated: negate, disabled: disable },
            FilterNode::Condition { column, op, value, values, .. } => FilterNode::Condition { column, op, value, values, negated: negate, disabled: disable },
            FilterNode::Custom { sql, .. } => FilterNode::Custom { sql, negated: negate, disabled: disable },
        }
    }

    pub(crate) fn negated(node: FilterNode) -> FilterNode {
        set_flags(node, true, false)
    }

    fn disabled(node: FilterNode) -> FilterNode {
        set_flags(node, false, true)
    }

    /// The spec's WHERE clause for one filter, and its binds.
    fn where_of(node: FilterNode) -> (String, Vec<Option<String>>) {
        let spec = DataSpec { filter: Some(node), ..Default::default() };
        let mut binds = Vec::new();
        let sql = where_clause(PG, &source(), &spec, &mut binds).unwrap();
        (sql, binds)
    }

    fn inner_sql(spec: &DataSpec) -> (String, Vec<Option<String>>) {
        let (sql, binds) = select_page_sql(PG, "s", "t", &source(), spec, 0, 10).unwrap();
        let start = sql.find(r#"FROM "s"."t""#).unwrap();
        (sql[start..].to_string(), binds)
    }

    #[test]
    fn sorts_by_header_keys_then_the_primary_key() {
        let key = |column: &str, descending| SortKey { column: column.into(), descending };
        let spec = DataSpec { sort: vec![key("Name", true), key("total", false)], ..Default::default() };
        assert_eq!(
            inner_sql(&spec).0,
            r#"FROM "s"."t" ORDER BY "s"."t"."Name" DESC, "s"."t"."total", "s"."t"."id" LIMIT 10 OFFSET 0) q"#
        );
    }

    #[test]
    fn filters_with_bound_values_and_keeps_typed_text_apart() {
        let spec = DataSpec {
            filter: Some(FilterNode::Group {
                op: GroupOp::And,
                negated: false,
                disabled: false,
                children: vec![
                    condition("id", FilterOp::Eq, Some("1")),
                    group(GroupOp::Or, vec![condition("Name", FilterOp::Ne, Some("x'y")), condition("Name", FilterOp::IsNull, None)]),
                    condition("total", FilterOp::IsNotNull, None),
                ],
            }),
            where_sql: Some("  price > 1 -- note  ".into()),
            order_sql: Some("price DESC --".into()),
            ..Default::default()
        };
        let (sql, binds) = inner_sql(&spec);
        assert_eq!(
            sql,
            "FROM \"s\".\"t\" WHERE (\"id\" = $1::integer AND (\"Name\" <> $2::character varying OR \"Name\" IS NULL) AND \"total\" IS NOT NULL) \
             AND (\nprice > 1 -- note\n) ORDER BY \nprice DESC --\n, \"s\".\"t\".\"id\" LIMIT 10 OFFSET 0) q"
        );
        assert_eq!(binds, [Some("1".to_string()), Some("x'y".to_string())]);

        let (count, count_binds) = count_sql(PG, "s", "t", &source(), &spec).unwrap();
        assert!(count.starts_with(r#"SELECT count(*) FROM "s"."t" WHERE ("id" = $1::integer"#), "{count}");
        assert_eq!(count_binds, binds);
    }

    #[test]
    fn blank_typed_text_and_empty_groups() {
        let blank = DataSpec { where_sql: Some(" \n ".into()), order_sql: Some("".into()), ..Default::default() };
        assert_eq!(inner_sql(&blank), inner_sql(&DataSpec::default()));
        let empty = |op| DataSpec { filter: Some(group(op, vec![])), ..Default::default() };
        assert_eq!(inner_sql(&empty(GroupOp::And)), inner_sql(&DataSpec::default()));
        assert_eq!(inner_sql(&empty(GroupOp::Or)), inner_sql(&DataSpec::default()));
    }

    #[test]
    fn every_operator_makes_its_condition() {
        let cases = [
            (condition("id", FilterOp::Lt, Some("5")), r#""id" < $1::integer"#, vec!["5"]),
            (condition("id", FilterOp::Le, Some("5")), r#""id" <= $1::integer"#, vec!["5"]),
            (condition("id", FilterOp::Gt, Some("5")), r#""id" > $1::integer"#, vec!["5"]),
            (condition("id", FilterOp::Ge, Some("5")), r#""id" >= $1::integer"#, vec!["5"]),
            (condition("id", FilterOp::Contains, Some("5")), r#""id"::text ILIKE $1::text"#, vec!["%5%"]),
            (condition("Name", FilterOp::BeginsWith, Some("a")), r#""Name"::text ILIKE $1::text"#, vec!["a%"]),
            (condition("Name", FilterOp::EndsWith, Some("a")), r#""Name"::text ILIKE $1::text"#, vec!["%a"]),
            (condition("Name", FilterOp::IsEmpty, None), r#""Name" = ''"#, vec![]),
            (list("id", FilterOp::Between, &["1", "9"]), r#""id" BETWEEN $1::integer AND $2::integer"#, vec!["1", "9"]),
            (list("id", FilterOp::In, &["1", "2", "3"]), r#""id" IN ($1::integer, $2::integer, $3::integer)"#, vec!["1", "2", "3"]),
        ];
        for (node, expected, binds) in cases {
            let (sql, bound) = where_of(node);
            assert_eq!(sql, format!(" WHERE {expected}"));
            assert_eq!(bound, binds.iter().map(|b| Some(b.to_string())).collect::<Vec<_>>());
        }
    }

    #[test]
    fn filter_values_are_cast_without_the_type_modifier() {
        // `$1::character varying(20)` would silently cut a longer value.
        assert_eq!(where_of(condition("Name", FilterOp::Eq, Some("x"))).0, r#" WHERE "Name" = $1::character varying"#);
    }

    #[test]
    fn like_patterns_escape_their_wildcards() {
        let pattern = |op, value| where_of(condition("Name", op, Some(value))).1[0].clone().unwrap();
        assert_eq!(pattern(FilterOp::Contains, r"50%_c\d"), r"%50\%\_c\\d%");
        assert_eq!(pattern(FilterOp::BeginsWith, "%"), r"\%%");
        assert_eq!(pattern(FilterOp::EndsWith, "_"), r"%\_");
    }

    #[test]
    fn negation_and_nesting() {
        let (sql, binds) = where_of(group(
            GroupOp::Or,
            vec![
                negated(condition("id", FilterOp::Contains, Some("1"))),
                negated(group(GroupOp::And, vec![condition("id", FilterOp::Eq, Some("2")), negated(custom("id > 3"))])),
            ],
        ));
        assert_eq!(
            sql,
            " WHERE (NOT (\"id\"::text ILIKE $1::text) OR NOT (\"id\" = $2::integer AND NOT (\nid > 3\n)))"
        );
        assert_eq!(binds, [Some("%1%".to_string()), Some("2".to_string())]);
    }

    #[test]
    fn custom_conditions_are_kept_apart_like_typed_text() {
        assert_eq!(where_of(group(GroupOp::And, vec![custom(" a = 1 -- x ")])).0, " WHERE ((\na = 1 -- x\n))");
    }

    #[test]
    fn disabled_nodes_bind_nothing_and_empty_groups_vanish() {
        // The bind after a disabled condition is still $1.
        let (sql, binds) = where_of(group(
            GroupOp::And,
            vec![disabled(condition("id", FilterOp::Eq, Some("1"))), condition("id", FilterOp::Eq, Some("2"))],
        ));
        assert_eq!(sql, r#" WHERE ("id" = $1::integer)"#);
        assert_eq!(binds, [Some("2".to_string())]);

        // All off under OR is no filter, not FALSE, at any depth.
        let off = group(
            GroupOp::Or,
            vec![disabled(condition("id", FilterOp::Eq, Some("1"))), group(GroupOp::And, vec![disabled(custom("nonsense"))])],
        );
        assert_eq!(where_of(off.clone()), (String::new(), vec![]));
        assert!(!filtered(&DataSpec { filter: Some(off), ..Default::default() }));

        // An incomplete disabled condition is never looked at.
        assert_eq!(where_of(group(GroupOp::And, vec![disabled(condition("nope", FilterOp::Eq, None))])).0, "");
    }

    #[test]
    fn only_a_real_filter_counts_as_filtered() {
        assert!(!filtered(&DataSpec::default()));
        assert!(!filtered(&DataSpec { where_sql: Some("  ".into()), sort: vec![SortKey { column: "id".into(), descending: false }], ..Default::default() }));
        assert!(filtered(&DataSpec { where_sql: Some("a".into()), ..Default::default() }));
        assert!(filtered(&DataSpec { filter: Some(condition("id", FilterOp::IsNull, None)), ..Default::default() }));
    }

    #[test]
    fn reads_the_filter_the_frontend_sends() {
        // The client's `id` is ignored, and the flags are optional.
        let node: FilterNode = serde_json::from_str(
            r#"{"kind": "group", "id": "n1", "op": "or", "children": [
                {"kind": "condition", "id": "n2", "column": "a", "op": "begins-with", "value": "x", "values": [], "negated": true, "disabled": false},
                {"kind": "condition", "column": "a", "op": "in", "value": null, "values": ["1"]},
                {"kind": "custom", "id": "n3", "sql": "true", "negated": false, "disabled": true}
            ]}"#,
        )
        .unwrap();
        let FilterNode::Group { op: GroupOp::Or, children, negated: false, disabled: false } = node else { panic!() };
        assert!(matches!(&children[0], FilterNode::Condition { op: FilterOp::BeginsWith, negated: true, .. }));
        assert!(matches!(&children[1], FilterNode::Condition { op: FilterOp::In, negated: false, .. }));
        assert!(matches!(&children[2], FilterNode::Custom { disabled: true, .. }));
    }

    #[test]
    fn rejects_columns_the_source_does_not_allow() {
        let source = DataSource { columns: vec![DataColumn { comparable: false, ..col("doc", "json") }, col("id", "integer")], ..source() };
        let reject = |spec: DataSpec| select_page_sql(PG, "s", "t", &source, &spec, 0, 10).unwrap_err();
        let sort = |column: &str| DataSpec { sort: vec![SortKey { column: column.into(), descending: false }], ..Default::default() };
        let filter = |node| DataSpec { filter: Some(node), ..Default::default() };

        assert!(reject(sort("nope")).contains("no longer exists"));
        assert!(reject(sort("doc")).contains("can't be compared"));
        assert!(reject(filter(condition("nope", FilterOp::IsNull, None))).contains("no longer exists"));
        assert!(reject(filter(condition("doc", FilterOp::Eq, Some("{}")))).contains("can't be compared"));
        assert!(reject(filter(condition("id", FilterOp::Eq, None))).contains("no value"));
        assert!(reject(filter(condition("doc", FilterOp::Gt, Some("1")))).contains("can't be compared"));
        assert!(reject(filter(list("doc", FilterOp::In, &["1"]))).contains("can't be compared"));
        assert!(reject(filter(list("doc", FilterOp::Between, &["1", "2"]))).contains("can't be compared"));
        assert!(reject(filter(condition("id", FilterOp::IsEmpty, None))).contains("isn't text"));
        assert!(reject(filter(list("id", FilterOp::Between, &["1"]))).contains("two values"));
        assert!(reject(filter(list("id", FilterOp::Between, &["1", ""]))).contains("two values"));
        assert!(reject(filter(list("id", FilterOp::In, &[]))).contains("no values"));
        assert!(reject(filter(list("id", FilterOp::In, &["", ""]))).contains("no values"));
        assert!(reject(filter(condition("id", FilterOp::Contains, None))).contains("no value"));
        assert!(reject(filter(custom("  "))).contains("empty"));
        // A null check works on any type.
        assert!(select_page_sql(PG, "s", "t", &source, &filter(condition("doc", FilterOp::IsNull, None)), 0, 10).is_ok());
        // And text matching works on the text the grid shows.
        assert!(select_page_sql(PG, "s", "t", &source, &filter(condition("doc", FilterOp::Contains, Some("a"))), 0, 10).is_ok());
    }

    #[test]
    fn builds_deletes_then_updates_then_inserts() {
        let batch = EditBatch {
            inserts: vec![vec![cell("Name", Some("new")), cell("id", Some("9"))], vec![]],
            updates: vec![
                RowUpdate { key: vec!["1".into()], values: vec![cell("Name", None), cell("id", Some("2"))] },
                RowUpdate { key: vec!["3".into()], values: vec![] },
            ],
            deletes: vec![vec!["5".into()]],
        };
        let statements = build_statements(PG, "public", "items", &source(), &batch).unwrap();
        let s = |sql: &str, binds: &[Option<&str>], single_row| Statement {
            sql: sql.into(),
            binds: binds.iter().map(|b| b.map(String::from)).collect(),
            single_row,
        };
        assert_eq!(
            statements,
            vec![
                s(r#"DELETE FROM "public"."items" WHERE "id" = $1::integer"#, &[Some("5")], true),
                s(
                    r#"UPDATE "public"."items" SET "Name" = $1::character varying(20), "id" = $2::integer WHERE "id" = $3::integer"#,
                    &[None, Some("2"), Some("1")],
                    true
                ),
                s(
                    r#"INSERT INTO "public"."items" ("Name", "id") VALUES ($1::character varying(20), $2::integer)"#,
                    &[Some("new"), Some("9")],
                    false
                ),
                s(r#"INSERT INTO "public"."items" DEFAULT VALUES"#, &[], false),
            ]
        );
    }

    #[test]
    fn composite_keys_and_rejections() {
        let composite = DataSource { primary_key: vec!["id".into(), "Name".into()], ..source() };
        let update = |key: &[&str], values| EditBatch {
            updates: vec![RowUpdate { key: key.iter().map(|k| k.to_string()).collect(), values }],
            ..Default::default()
        };
        let statements = build_statements(PG, "s", "t", &composite, &update(&["1", "a"], vec![cell("id", Some("2"))])).unwrap();
        assert!(statements[0].sql.ends_with(r#"WHERE "id" = $2::integer AND "Name" = $3::character varying(20)"#));

        let reject = |source: &DataSource, batch: &EditBatch| build_statements(PG, "s", "t", source, batch).unwrap_err();
        assert!(reject(&composite, &update(&["1"], vec![cell("id", Some("2"))])).contains("primary key"));
        assert!(reject(&source(), &update(&["1"], vec![cell("total", Some("2"))])).contains("Generated column"));
        assert!(reject(&source(), &update(&["1"], vec![cell("nope", Some("2"))])).contains("no longer exists"));
        assert!(reject(&source(), &update(&["1"], vec![cell("id", Some("2")), cell("id", Some("3"))])).contains("twice"));
        let keyless = DataSource { primary_key: vec![], read_only: Some("no key".into()), ..source() };
        assert_eq!(reject(&keyless, &EditBatch { inserts: vec![vec![]], ..Default::default() }), "no key");
    }
}
