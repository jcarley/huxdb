//! SQLite's table designer: loading a table's design from its `CREATE` text checked
//! against the PRAGMAs, the statements for a new table and for the changes SQLite's
//! `ALTER TABLE` can make, and Save. Every other change needs the table rebuilt, which
//! the generator reports instead of running.

use std::collections::{HashMap, HashSet};

use sqlx::pool::PoolConnection;
use sqlx::{AssertSqlSafe, Sqlite, SqliteConnection, SqlitePool};

use super::model::{ColumnDesign, ForeignKeyAction, ForeignKeyDesign, IndexDesign, TableDesign, TriggerDesign, TriggerTiming};
use super::sqlite_create::{parse_create_index, parse_create_table, parse_create_trigger};
use super::view_sqlite::{begin_immediate, end_write, err, prepare_error, qualify_trigger};
use crate::sql::{qualified, quote_ident};
use crate::sql_sqlite::{Token, lex};

/// The types a STRICT table's columns may have.
const STRICT_TYPES: [&str; 6] = ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"];

/// What Save would run, and the changes it can't make without rebuilding the table.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub statements: Vec<String>,
    pub rebuild: Vec<String>,
}

impl Plan {
    /// SQL Preview's text: what Save runs, a rebuild with comments where the database
    /// decides what happens.
    pub fn preview(self) -> Vec<String> {
        self.statements
    }
}

// --- Load ---------------------------------------------------------------------------

/// A column as `pragma_table_xinfo` gives it: name, declared type, not null, default,
/// primary key position, hidden.
type PragmaColumn = (String, String, bool, Option<String>, i64, i64);

async fn pragma_columns(conn: &mut SqliteConnection, schema: &str, table: &str) -> Result<Vec<PragmaColumn>, String> {
    sqlx::query_as("SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?2, ?1) WHERE hidden <> 1 ORDER BY cid")
        .bind(schema)
        .bind(table)
        .fetch_all(&mut *conn)
        .await
        .map_err(err)
}

/// The design the PRAGMAs alone give, for a table whose text huxdb can't read.
fn design_from_pragmas(columns: &[PragmaColumn]) -> Vec<ColumnDesign> {
    columns
        .iter()
        .map(|(name, data_type, not_null, default, pk, _)| ColumnDesign {
            original_name: Some(name.clone()),
            name: name.clone(),
            data_type: data_type.clone(),
            not_null: *not_null,
            default: default.clone(),
            key_order: (*pk > 0).then_some(*pk as u32),
            ..Default::default()
        })
        .collect()
}

/// Whether the parsed columns are the ones SQLite has: names in order, keys, NOT NULL.
/// SQLite reports a key field of a WITHOUT ROWID or STRICT table as NOT NULL even when
/// its text doesn't say so, and the design keeps what the text says.
fn agrees(parsed: &[ColumnDesign], pragma: &[PragmaColumn]) -> bool {
    parsed.len() == pragma.len()
        && parsed.iter().zip(pragma).all(|(c, (name, _, not_null, _, pk, _))| {
            let implied = *not_null && !c.not_null && c.key_order.is_some();
            c.name == *name && (c.not_null == *not_null || implied) && c.key_order.unwrap_or(0) as i64 == *pk
        })
}

pub async fn load_table_design(pool: &SqlitePool, schema: &str, table: &str) -> Result<TableDesign, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    load_on(&mut conn, schema, table).await
}

pub(super) async fn load_on(conn: &mut SqliteConnection, schema: &str, table: &str) -> Result<TableDesign, String> {
    let found: Option<(String, String)> = sqlx::query_as("SELECT name, type FROM pragma_table_list WHERE schema = ?1 AND name = ?2 COLLATE NOCASE")
        .bind(schema)
        .bind(table)
        .fetch_optional(&mut *conn)
        .await
        .map_err(err)?;
    let Some((name, kind)) = found else { return Err(format!("Table {} no longer exists.", qualified(schema, table))) };
    let pragma = pragma_columns(conn, schema, &name).await?;
    let mut design = TableDesign { schema: schema.to_string(), name: name.clone(), ..Default::default() };

    let schema_table = format!("{}.sqlite_schema", quote_ident(schema));
    let read_only = |reason: &str, mut design: TableDesign| {
        design.columns = design_from_pragmas(&pragma);
        design.read_only = Some(reason.to_string());
        design
    };
    if kind != "table" {
        return Ok(read_only(&format!("This is a {kind} table, which the designer doesn't change."), design));
    }
    if name.to_ascii_lowercase().starts_with("sqlite_") {
        return Ok(read_only("SQLite's own tables can't be changed.", design));
    }
    let sql = format!("SELECT sql FROM {schema_table} WHERE type = 'table' AND name = ?1");
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql)).bind(&name).fetch_optional(&mut *conn).await.map_err(err)?.flatten();
    let parsed = match text.as_deref().map(parse_create_table) {
        Some(Ok(parsed)) => parsed,
        Some(Err(e)) => return Ok(read_only(&e, design)),
        None => return Ok(read_only("SQLite has no definition for this table.", design)),
    };
    if !agrees(&parsed.columns, &pragma) {
        return Ok(read_only("huxdb read this table's definition differently from SQLite, so it shows only what SQLite reports.", design));
    }
    let key_count = sqlx::query_scalar::<_, i64>("SELECT count(DISTINCT id) FROM pragma_foreign_key_list(?2, ?1)")
        .bind(schema)
        .bind(&name)
        .fetch_one(&mut *conn)
        .await
        .map_err(err)?;
    if key_count != parsed.foreign_keys.len() as i64 {
        return Ok(read_only("huxdb read this table's foreign keys differently from SQLite.", design));
    }

    design.columns = parsed.columns;
    design.primary_key_name = parsed.primary_key_name;
    design.uniques = parsed.uniques;
    design.checks = parsed.checks;
    design.foreign_keys = parsed.foreign_keys.into_iter().map(|fk| ForeignKeyDesign { ref_schema: schema.to_string(), ..fk }).collect();
    design.options = parsed.options;
    design.unmodeled = parsed.unmodeled;

    // Indexes a constraint made (`sqlite_autoindex_*`) have no text and show as that constraint.
    let sql = format!("SELECT name, sql FROM {schema_table} WHERE type = 'index' AND tbl_name = ?1 COLLATE NOCASE AND sql IS NOT NULL ORDER BY rowid");
    let indexes: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(sql)).bind(&name).fetch_all(&mut *conn).await.map_err(err)?;
    for (index, text) in indexes {
        match parse_create_index(&text) {
            Ok(x) => design.indexes.push(x),
            Err(e) => {
                design.read_only = Some(format!("Index \"{index}\": {e}"));
                return Ok(design);
            }
        }
    }
    let sql = format!("SELECT name, sql FROM {schema_table} WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE AND sql IS NOT NULL ORDER BY rowid");
    let triggers: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(sql)).bind(&name).fetch_all(&mut *conn).await.map_err(err)?;
    design.triggers = triggers.iter().map(|(n, text)| parse_create_trigger(n, text)).collect();
    Ok(design)
}

/// Column names of a table, for a foreign key's referenced fields.
pub async fn list_columns(pool: &SqlitePool, schema: &str, table: &str) -> Result<Vec<String>, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    Ok(pragma_columns(&mut conn, schema, table).await?.into_iter().map(|c| c.0).collect())
}

// --- Validation ---------------------------------------------------------------------

fn label(kind: &str, index: usize, name: &str) -> String {
    if name.is_empty() { format!("{kind} {}", index + 1) } else { format!("{kind} \"{name}\"") }
}

/// Checks a normalized design against SQLite's rules. The designer repeats these per
/// cell; this has the final say.
pub fn validate(design: &TableDesign) -> Result<(), String> {
    if design.name.is_empty() {
        return Err("Table name is required.".into());
    }
    if design.columns.is_empty() {
        return Err("A table needs at least one field.".into());
    }
    let strict = design.options.strict;
    let mut names = HashSet::new();
    for (i, c) in design.columns.iter().enumerate() {
        let label = label("Field", i, &c.name);
        if c.name.is_empty() {
            return Err(format!("{label}: name is required."));
        }
        // SQLite's names ignore ASCII case.
        if !names.insert(c.name.to_ascii_lowercase()) {
            return Err(format!("{label}: the name is used more than once."));
        }
        if strict && !STRICT_TYPES.iter().any(|t| t.eq_ignore_ascii_case(&c.data_type)) {
            return Err(format!("{label}: a STRICT table's fields must be INT, INTEGER, REAL, TEXT, BLOB or ANY."));
        }
        if strict && c.length.is_some() {
            return Err(format!("{label}: a STRICT table's types take no length."));
        }
        if c.length.is_some_and(|n| n <= 0) {
            return Err(format!("{label}: length must be greater than 0."));
        }
        if c.scale.is_some_and(|n| n < 0) {
            return Err(format!("{label}: scale can't be negative."));
        }
        if c.scale.is_some() && c.length.is_none() {
            return Err(format!("{label}: scale needs a length."));
        }
        if c.default.is_some() && c.generated.is_some() {
            return Err(format!("{label}: a field can have a default or a generated expression, not both."));
        }
        if c.autoincrement && !(c.data_type.eq_ignore_ascii_case("INTEGER") && c.key_order.is_some() && key_columns(design) == 1) {
            return Err(format!("{label}: AUTOINCREMENT needs an INTEGER field that is the whole primary key."));
        }
    }
    if design.options.without_rowid {
        if key_columns(design) == 0 {
            return Err("Options: a WITHOUT ROWID table needs a primary key.".into());
        }
        if design.columns.iter().any(|c| c.autoincrement) {
            return Err("Options: a WITHOUT ROWID table can't use AUTOINCREMENT.".into());
        }
    }
    let has = |name: &String| names.contains(&name.to_ascii_lowercase());
    let missing = |label: &str, list: &[String]| match list.iter().find(|c| !has(c)) {
        Some(c) => Err(format!("{label}: there is no field \"{c}\".")),
        None => Ok(()),
    };

    let mut index_names = HashSet::new();
    for (i, x) in design.indexes.iter().enumerate() {
        let label = label("Index", i, &x.name);
        if x.name.is_empty() {
            return Err(format!("{label}: name is required."));
        }
        if !index_names.insert(x.name.to_ascii_lowercase()) {
            return Err(format!("{label}: the name is used by another index."));
        }
        if x.columns.is_empty() {
            return Err(format!("{label}: choose at least one field."));
        }
    }
    for (i, x) in design.foreign_keys.iter().enumerate() {
        let label = label("Foreign key", i, &x.name);
        if x.columns.is_empty() {
            return Err(format!("{label}: choose at least one field."));
        }
        missing(&label, &x.columns)?;
        if x.ref_table.is_empty() {
            return Err(format!("{label}: choose the referenced table."));
        }
        if !x.ref_schema.is_empty() && x.ref_schema != design.schema {
            return Err(format!("{label}: SQLite's foreign keys refer to tables of their own database."));
        }
        // No referenced fields means the referenced table's primary key.
        if !x.ref_columns.is_empty() && x.ref_columns.len() != x.columns.len() {
            return Err(format!("{label}: choose one referenced field for each field, or none for the primary key."));
        }
    }
    for (i, x) in design.uniques.iter().enumerate() {
        let label = label("Unique", i, &x.name);
        if x.columns.is_empty() {
            return Err(format!("{label}: choose at least one field."));
        }
        missing(&label, &x.columns)?;
    }
    for (i, x) in design.checks.iter().enumerate() {
        if x.expression.is_empty() {
            return Err(format!("{}: the expression is required.", label("Check", i, &x.name)));
        }
    }
    let mut trigger_names = HashSet::new();
    for (i, t) in design.triggers.iter().enumerate() {
        let label = label("Trigger", i, &t.name);
        if t.name.is_empty() {
            return Err(format!("{label}: name is required."));
        }
        if !trigger_names.insert(t.name.to_ascii_lowercase()) {
            return Err(format!("{label}: the name is used by another trigger."));
        }
        if t.definition.is_some() {
            continue;
        }
        if [t.on_insert, t.on_update, t.on_delete].iter().filter(|&&e| e).count() != 1 || t.on_truncate {
            return Err(format!("{label}: choose one event: Insert, Update or Delete."));
        }
        missing(&label, &t.update_columns)?;
        if t.body.is_none() {
            return Err(format!("{label}: the statements to run are required."));
        }
    }
    Ok(())
}

pub(super) fn key_columns(design: &TableDesign) -> usize {
    design.columns.iter().filter(|c| c.key_order.is_some()).count()
}

// --- SQL ----------------------------------------------------------------------------

/// A declared type as SQL: bare when it is plain words, quoted otherwise.
fn type_sql(c: &ColumnDesign) -> String {
    if c.data_type.is_empty() {
        return String::new();
    }
    let plain = c.data_type.split(' ').all(|w| !w.is_empty() && w.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'));
    let mut text = if plain { c.data_type.clone() } else { quote_ident(&c.data_type) };
    match (c.length, c.scale) {
        (Some(l), Some(s)) => text.push_str(&format!("({l}, {s})")),
        (Some(l), None) => text.push_str(&format!("({l})")),
        _ => {}
    }
    text
}

/// Whether a default is a literal SQLite takes as written: a number, a string, a blob,
/// NULL, TRUE, FALSE or a CURRENT_ keyword. Anything else goes in parentheses.
fn literal_default(text: &str) -> bool {
    let tokens = lex(text);
    match tokens.as_slice() {
        [Token::Number(_)] | [Token::Str(_)] | [Token::Word(_)] => true,
        [Token::Punct('+' | '-'), Token::Number(_)] => true,
        [Token::Word(x), Token::Str(_)] => x.eq_ignore_ascii_case("x"),
        _ => false,
    }
}

/// Whether ALTER TABLE ADD COLUMN accepts the default: SQLite refuses an expression in
/// parentheses and the CURRENT_ keywords there.
fn constant_default(text: &str) -> bool {
    literal_default(text) && !lex(text).iter().any(|t| ["CURRENT_TIME", "CURRENT_DATE", "CURRENT_TIMESTAMP"].iter().any(|k| t.is(k)))
}

fn default_sql(text: &str) -> String {
    if literal_default(text) { text.to_string() } else { format!("({text})") }
}

/// A column's definition. `inline_key` puts the primary key on the column, which
/// AUTOINCREMENT requires; `primary_key_name` names it there.
fn column_sql(c: &ColumnDesign, inline_key: Option<&Option<String>>) -> String {
    let mut sql = quote_ident(&c.name);
    let data_type = type_sql(c);
    if !data_type.is_empty() {
        sql.push(' ');
        sql.push_str(&data_type);
    }
    if let Some(name) = inline_key {
        if let Some(name) = name {
            sql.push_str(&format!(" CONSTRAINT {}", quote_ident(name)));
        }
        sql.push_str(" PRIMARY KEY");
        if c.autoincrement {
            sql.push_str(" AUTOINCREMENT");
        }
    }
    if c.not_null {
        sql.push_str(" NOT NULL");
    }
    if let Some(default) = &c.default {
        sql.push_str(&format!(" DEFAULT {}", default_sql(default)));
    }
    if let Some(collation) = &c.collation {
        sql.push_str(&format!(" COLLATE {}", quote_ident(collation)));
    }
    if let Some(generated) = &c.generated {
        sql.push_str(&format!(" GENERATED ALWAYS AS ({generated}) {}", if c.generated_stored { "STORED" } else { "VIRTUAL" }));
    }
    sql
}

fn constraint_name(name: &str) -> String {
    if name.is_empty() { String::new() } else { format!("CONSTRAINT {} ", quote_ident(name)) }
}

fn names_sql(names: &[String]) -> String {
    names.iter().map(|n| quote_ident(n)).collect::<Vec<_>>().join(", ")
}

fn action_sql(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::NoAction => "NO ACTION",
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    }
}

fn foreign_key_sql(fk: &ForeignKeyDesign) -> String {
    // SQLite's REFERENCES names a table of the child's own database, unqualified.
    let mut sql = format!("{}FOREIGN KEY ({}) REFERENCES {}", constraint_name(&fk.name), names_sql(&fk.columns), quote_ident(&fk.ref_table));
    if !fk.ref_columns.is_empty() {
        sql.push_str(&format!(" ({})", names_sql(&fk.ref_columns)));
    }
    if fk.on_delete != ForeignKeyAction::NoAction {
        sql.push_str(&format!(" ON DELETE {}", action_sql(fk.on_delete)));
    }
    if fk.on_update != ForeignKeyAction::NoAction {
        sql.push_str(&format!(" ON UPDATE {}", action_sql(fk.on_update)));
    }
    sql
}

/// `CREATE TABLE` with every field and constraint. A single-field key with
/// AUTOINCREMENT goes on its field, since SQLite allows it nowhere else.
pub fn create_table_sql(design: &TableDesign) -> String {
    let mut keys: Vec<&ColumnDesign> = design.columns.iter().filter(|c| c.key_order.is_some()).collect();
    keys.sort_by_key(|c| c.key_order);
    let inline = keys.len() == 1 && keys[0].autoincrement;
    let mut parts: Vec<String> = design
        .columns
        .iter()
        .map(|c| column_sql(c, (inline && c.key_order.is_some()).then_some(&design.primary_key_name)))
        .collect();
    if !keys.is_empty() && !inline {
        let names: Vec<String> = keys.iter().map(|c| c.name.clone()).collect();
        parts.push(format!("{}PRIMARY KEY ({})", constraint_name(design.primary_key_name.as_deref().unwrap_or("")), names_sql(&names)));
    }
    parts.extend(design.uniques.iter().map(|u| format!("{}UNIQUE ({})", constraint_name(&u.name), names_sql(&u.columns))));
    parts.extend(design.checks.iter().map(|x| format!("{}CHECK ({})", constraint_name(&x.name), x.expression)));
    parts.extend(design.foreign_keys.iter().map(foreign_key_sql));
    let mut options = Vec::new();
    if design.options.without_rowid {
        options.push("WITHOUT ROWID");
    }
    if design.options.strict {
        options.push("STRICT");
    }
    let options = if options.is_empty() { String::new() } else { format!(" {}", options.join(", ")) };
    format!("CREATE TABLE {} (\n  {}\n){options}", qualified(&design.schema, &design.name), parts.join(",\n  "))
}

/// `CREATE INDEX`: a key naming one of the table's fields is quoted, any other is an
/// expression in parentheses.
pub(super) fn create_index_sql(design: &TableDesign, x: &IndexDesign) -> String {
    let keys: Vec<String> = x
        .columns
        .iter()
        .map(|k| {
            let mut key = if design.columns.iter().any(|c| c.name == k.column) { quote_ident(&k.column) } else { format!("({})", k.column) };
            if let Some(collation) = &k.collation {
                key.push_str(&format!(" COLLATE {}", quote_ident(collation)));
            }
            if k.descending {
                key.push_str(" DESC");
            }
            key
        })
        .collect();
    let predicate = x.predicate.as_ref().map(|p| format!(" WHERE {p}")).unwrap_or_default();
    // The index is named in the table's database; its table, unqualified, is looked up there.
    format!(
        "CREATE {}INDEX {} ON {} ({}){predicate}",
        if x.unique { "UNIQUE " } else { "" },
        qualified(&design.schema, &x.name),
        quote_ident(&design.name),
        keys.join(", ")
    )
}

/// `CREATE TRIGGER`, named in the table's database: unqualified, SQLite would look for
/// the table in `main`.
pub(super) fn create_trigger_sql(design: &TableDesign, t: &TriggerDesign) -> String {
    if let Some(definition) = &t.definition {
        return qualify_trigger(definition, &design.schema);
    }
    let timing = match t.timing {
        TriggerTiming::Before => "BEFORE",
        TriggerTiming::After => "AFTER",
    };
    let event = if t.on_insert {
        "INSERT".to_string()
    } else if t.on_delete {
        "DELETE".to_string()
    } else if t.update_columns.is_empty() {
        "UPDATE".to_string()
    } else {
        format!("UPDATE OF {}", names_sql(&t.update_columns))
    };
    let when = t.when.as_ref().map(|w| format!(" WHEN {w}")).unwrap_or_default();
    let body = t.body.as_deref().unwrap_or("").trim();
    let end = if body.ends_with(';') { "" } else { ";" };
    format!(
        "CREATE TRIGGER {} {timing} {event} ON {} FOR EACH ROW{when}\nBEGIN\n  {body}{end}\nEND",
        qualified(&design.schema, &t.name),
        quote_ident(&design.name)
    )
}

// --- The generator ------------------------------------------------------------------

/// How the edit renamed the original's fields: original name → new name. Dropped
/// fields aren't in it.
pub(super) fn renames(original: &TableDesign, edited: &TableDesign) -> HashMap<String, String> {
    edited
        .columns
        .iter()
        .filter_map(|c| c.original_name.as_ref().filter(|o| original.columns.iter().any(|oc| &oc.name == *o)).map(|o| (o.clone(), c.name.clone())))
        .collect()
}

/// The original's objects with the edit's field renames applied, so an object the edit
/// didn't touch compares equal.
pub(super) fn renamed(original: &TableDesign, map: &HashMap<String, String>) -> TableDesign {
    let name = |n: &String| map.get(n).cloned().unwrap_or_else(|| n.clone());
    let names = |list: &[String]| list.iter().map(name).collect::<Vec<_>>();
    let mut o = original.clone();
    for x in &mut o.indexes {
        for k in &mut x.columns {
            k.column = name(&k.column);
        }
    }
    for u in &mut o.uniques {
        u.columns = names(&u.columns);
    }
    for fk in &mut o.foreign_keys {
        fk.columns = names(&fk.columns);
        // As the frontend's `isSelfReference` decides it, which renames the referenced side too.
        if fk.ref_table == original.name {
            fk.ref_columns = names(&fk.ref_columns);
        }
    }
    for t in &mut o.triggers {
        t.update_columns = names(&t.update_columns);
    }
    o
}

/// What the designer doesn't hold for SQLite, cleared so it can't tell two designs apart.
pub(super) fn comparable_index(x: &IndexDesign) -> IndexDesign {
    IndexDesign { original_name: None, comment: None, method: String::new(), ..x.clone() }
}

pub(super) fn comparable_trigger(t: &TriggerDesign) -> TriggerDesign {
    TriggerDesign { original_name: None, comment: None, enabled: Default::default(), ..t.clone() }
}

/// The parts of a kept field that only a rebuild can change, by what the user calls them.
fn column_changes(o: &ColumnDesign, e: &ColumnDesign) -> Vec<&'static str> {
    let mut changes = Vec::new();
    if (&o.data_type, o.length, o.scale) != (&e.data_type, e.length, e.scale) {
        changes.push("type");
    }
    if o.not_null != e.not_null {
        changes.push("Not Null");
    }
    if o.default != e.default {
        changes.push("default");
    }
    if o.collation != e.collation {
        changes.push("collation");
    }
    if o.key_order != e.key_order {
        changes.push("primary key");
    }
    if o.autoincrement != e.autoincrement {
        changes.push("AUTOINCREMENT");
    }
    if (&o.generated, o.generated_stored) != (&e.generated, e.generated_stored) {
        changes.push("generated expression");
    }
    changes
}

/// The plan for a normalized, validated design: a new table's statements, or the
/// changes `ALTER TABLE`, `CREATE` and `DROP` can make to an existing one, with
/// everything else listed as needing a rebuild.
pub fn generate_table_ddl(original: Option<&TableDesign>, edited: &TableDesign) -> Result<Plan, String> {
    if let Some(reason) = &edited.read_only {
        return Err(reason.clone());
    }
    let Some(original) = original else {
        let mut statements = vec![create_table_sql(edited)];
        statements.extend(edited.indexes.iter().map(|x| create_index_sql(edited, x)));
        statements.extend(edited.triggers.iter().map(|t| create_trigger_sql(edited, t)));
        return Ok(Plan { statements, rebuild: Vec::new() });
    };
    let map = renames(original, edited);
    let before = renamed(original, &map);
    let mut rebuild = Vec::new();

    if (original.options.without_rowid, original.options.strict) != (edited.options.without_rowid, edited.options.strict) {
        rebuild.push("the table's options (WITHOUT ROWID, STRICT)".to_string());
    }
    // Kept fields must stay in their order, with added ones after them: ADD COLUMN appends.
    let kept: Vec<&String> = original.columns.iter().filter_map(|c| map.get(&c.name)).collect();
    let mut seen_new = false;
    let mut order: Vec<&String> = Vec::new();
    for c in &edited.columns {
        let is_kept = c.original_name.as_ref().is_some_and(|o| map.contains_key(o));
        if is_kept {
            if seen_new {
                rebuild.push("the order of the fields (added fields go last)".to_string());
                break;
            }
            order.push(&c.name);
        } else {
            seen_new = true;
        }
    }
    if order.len() == kept.len() && order != kept {
        rebuild.push("the order of the fields".to_string());
    }
    for e in &edited.columns {
        let found = e.original_name.as_ref().and_then(|o| original.columns.iter().find(|oc| &oc.name == o));
        match found {
            Some(o) => {
                let changes = column_changes(o, e);
                if !changes.is_empty() {
                    rebuild.push(format!("field \"{}\": its {}", e.name, changes.join(", ")));
                }
            }
            None => {
                let field = format!("new field \"{}\"", e.name);
                if e.key_order.is_some() {
                    rebuild.push(format!("{field}: in the primary key"));
                }
                if e.not_null && e.default.is_none() {
                    rebuild.push(format!("{field}: Not Null without a default"));
                }
                if e.default.as_deref().is_some_and(|d| !constant_default(d)) {
                    rebuild.push(format!("{field}: a default that isn't a constant"));
                }
                if e.generated.is_some() && e.generated_stored {
                    rebuild.push(format!("{field}: a stored generated expression"));
                }
            }
        }
    }
    if before.primary_key_name != edited.primary_key_name {
        rebuild.push("the primary key's name".to_string());
    }
    if before.uniques != edited.uniques {
        rebuild.push("the uniques".to_string());
    }
    if before.checks != edited.checks {
        rebuild.push("the checks".to_string());
    }
    if before.foreign_keys != edited.foreign_keys {
        rebuild.push("the foreign keys".to_string());
    }

    let mut drop_triggers = Vec::new();
    let mut create_triggers = Vec::new();
    for o in &before.triggers {
        let kept = edited.triggers.iter().find(|e| e.original_name.as_deref() == Some(&o.name));
        match kept {
            Some(e) if e.name == o.name && comparable_trigger(e) == comparable_trigger(o) => {}
            Some(e) if e.definition.is_some() && e.name != o.name => {
                return Err(format!("Trigger \"{}\": huxdb can't rename a trigger it can't read.", o.name));
            }
            Some(e) => {
                drop_triggers.push(format!("DROP TRIGGER {}", qualified(&edited.schema, &o.name)));
                create_triggers.push(create_trigger_sql(edited, e));
            }
            None => drop_triggers.push(format!("DROP TRIGGER {}", qualified(&edited.schema, &o.name))),
        }
    }
    create_triggers.extend(edited.triggers.iter().filter(|e| e.original_name.is_none()).map(|e| create_trigger_sql(edited, e)));

    let mut drop_indexes = Vec::new();
    let mut create_indexes = Vec::new();
    for o in &before.indexes {
        let kept = edited.indexes.iter().find(|e| e.original_name.as_deref() == Some(&o.name));
        match kept {
            Some(e) if e.name == o.name && comparable_index(e) == comparable_index(o) => {}
            Some(e) => {
                drop_indexes.push(format!("DROP INDEX {}", qualified(&edited.schema, &o.name)));
                create_indexes.push(create_index_sql(edited, e));
            }
            None => drop_indexes.push(format!("DROP INDEX {}", qualified(&edited.schema, &o.name))),
        }
    }
    create_indexes.extend(edited.indexes.iter().filter(|e| e.original_name.is_none()).map(|e| create_index_sql(edited, e)));

    let table = qualified(&edited.schema, &original.name);
    let mut statements = drop_triggers;
    statements.extend(drop_indexes);
    for o in &original.columns {
        if !map.contains_key(&o.name) {
            statements.push(format!("ALTER TABLE {table} DROP COLUMN {}", quote_ident(&o.name)));
        }
    }
    for o in &original.columns {
        if let Some(to) = map.get(&o.name).filter(|to| **to != o.name) {
            statements.push(format!("ALTER TABLE {table} RENAME COLUMN {} TO {}", quote_ident(&o.name), quote_ident(to)));
        }
    }
    for e in edited.columns.iter().filter(|e| !e.original_name.as_ref().is_some_and(|o| map.contains_key(o))) {
        statements.push(format!("ALTER TABLE {table} ADD COLUMN {}", column_sql(e, None)));
    }
    statements.extend(create_indexes);
    statements.extend(create_triggers);

    if !rebuild.is_empty() {
        if !original.unmodeled.is_empty() {
            return Err(format!(
                "These changes need the table rebuilt, which would lose what the designer doesn't hold:\n{}",
                original.unmodeled.join("\n")
            ));
        }
        let statements = super::sqlite_rebuild::preview(original, edited, &rebuild);
        return Ok(Plan { statements, rebuild });
    }
    if statements.is_empty() && comparable(original) != comparable(edited) {
        // Every difference must become a statement or a rebuild; this one became neither.
        return Err("huxdb can't tell how to save this change.".into());
    }
    Ok(Plan { statements, rebuild })
}

/// A design without what SQLite doesn't store, for the generator's last check.
fn comparable(design: &TableDesign) -> TableDesign {
    TableDesign {
        comment: None,
        columns: design.columns.iter().map(|c| ColumnDesign { comment: None, identity: None, ..c.clone() }).collect(),
        indexes: design.indexes.iter().map(|x| IndexDesign { original_name: x.original_name.clone(), ..comparable_index(x) }).collect(),
        triggers: design.triggers.iter().map(|t| TriggerDesign { original_name: t.original_name.clone(), ..comparable_trigger(t) }).collect(),
        ..design.clone()
    }
}

// --- Save ---------------------------------------------------------------------------

/// The table's triggers that don't compile now, with the reason. A trigger compiles only
/// when a statement that fires it is prepared, so one is prepared, never run.
pub(super) async fn broken_triggers(conn: &mut SqliteConnection, design: &TableDesign, names: &[String]) -> Result<Vec<String>, String> {
    let target = qualified(&design.schema, &design.name);
    let mut broken = Vec::new();
    for name in names {
        let Some(t) = design.triggers.iter().find(|t| &t.name == name) else { continue };
        let probe = if t.on_insert {
            format!("INSERT INTO {target} DEFAULT VALUES")
        } else if t.on_delete {
            format!("DELETE FROM {target} WHERE 0")
        } else {
            let column = match t.update_columns.first() {
                Some(c) => c.clone(),
                None => match design.columns.iter().find(|c| c.generated.is_none()) {
                    Some(c) => c.name.clone(),
                    None => continue,
                },
            };
            let column = quote_ident(&column);
            format!("UPDATE {target} SET {column} = {column} WHERE 0")
        };
        if let Some(error) = prepare_error(conn, &probe).await? {
            broken.push(format!("Trigger \"{name}\" doesn't work: {error}"));
        }
    }
    Ok(broken)
}

/// Creates or alters the table in one transaction and returns it as reloaded. A change
/// that needs a rebuild, or a trigger that doesn't compile afterwards, saves nothing.
pub async fn save_table_design(pool: &SqlitePool, original: Option<&TableDesign>, edited: &TableDesign) -> Result<TableDesign, String> {
    if let Some(reason) = original.and_then(|o| o.read_only.as_ref()) {
        return Err(reason.clone());
    }
    let plan = generate_table_ddl(original, edited)?;
    if let Some(original) = original.filter(|_| !plan.rebuild.is_empty()) {
        return super::sqlite_rebuild::rebuild(pool, original, edited).await;
    }
    let name = original.map_or(&edited.name, |o| &o.name).clone();
    // Triggers created by this save, which SQLite doesn't check when it creates them.
    let created: Vec<String> = edited
        .triggers
        .iter()
        .filter(|t| plan.statements.iter().any(|s| s.starts_with("CREATE TRIGGER") && *s == create_trigger_sql(edited, t)))
        .map(|t| t.name.clone())
        .collect();
    let mut conn = pool.acquire().await.map_err(err)?;
    begin_immediate(&mut conn).await?;
    let result = run_plan(&mut conn, &plan.statements, edited, original.map(|o| o.name.as_str()), &created).await;
    end_write(&mut conn, result).await?;
    load_on(&mut conn, &edited.schema, &name).await
}

async fn run_plan(conn: &mut PoolConnection<Sqlite>, statements: &[String], edited: &TableDesign, existing: Option<&str>, created: &[String]) -> Result<(), String> {
    // Views and other tables' triggers that read the table: DROP COLUMN doesn't check a
    // trigger that writes the dropped field, so they are checked after the change.
    let (dependents, broken_before) = match existing {
        Some(table) => {
            let dependents = super::sqlite_rebuild::dependents(conn, &edited.schema, table).await?;
            let before = super::sqlite_rebuild::broken_names(conn, &edited.schema, &dependents).await?;
            (dependents, before)
        }
        None => Default::default(),
    };
    for statement in statements {
        sqlx::raw_sql(AssertSqlSafe(statement.as_str()))
            .execute(&mut **conn)
            .await
            .map_err(|e| format!("{}\n\nFailed statement:\n{statement}", err(e)))?;
    }
    let mut broken = broken_triggers(conn, edited, created).await?;
    let all: Vec<_> = dependents.iter().collect();
    for (name, kind, e) in super::sqlite_rebuild::broken_dependents(conn, &edited.schema, &all).await? {
        if !broken_before.contains(&name) {
            broken.push(format!("{kind} \"{name}\" wouldn't work after the change: {e}"));
        }
    }
    if broken.is_empty() { Ok(()) } else { Err(broken.join("\n")) }
}

#[cfg(test)]
mod tests {
    use super::super::model::{CheckDesign, IndexColumn, UniqueDesign};
    use super::*;
    use crate::connections::model::{AttachedDatabase, sample_sqlite};
    use crate::connections::sqlite::{pool as open_pool, tests::make_db};

    fn column(name: &str, data_type: &str) -> ColumnDesign {
        ColumnDesign { original_name: None, name: name.into(), data_type: data_type.into(), ..Default::default() }
    }

    fn new_table() -> TableDesign {
        TableDesign {
            schema: "main".into(),
            name: "item".into(),
            primary_key_name: Some("item_pk".into()),
            columns: vec![
                ColumnDesign { key_order: Some(1), autoincrement: true, ..column("id", "INTEGER") },
                ColumnDesign { not_null: true, collation: Some("NOCASE".into()), ..column("name", "TEXT") },
                ColumnDesign { length: Some(10), scale: Some(2), default: Some("0".into()), ..column("price", "DECIMAL") },
                ColumnDesign { default: Some("CURRENT_TIMESTAMP".into()), ..column("added", "") },
                ColumnDesign { default: Some("1 + 1".into()), ..column("n", "unsigned big int") },
                ColumnDesign { generated: Some("price * 2".into()), generated_stored: true, ..column("double", "REAL") },
                column("parent", "INTEGER"),
                ColumnDesign { default: Some("X'00ff'".into()), ..column("raw", "BLOB") },
            ],
            uniques: vec![UniqueDesign { name: "uq_name".into(), columns: vec!["name".into()], ..Default::default() }],
            checks: vec![CheckDesign { name: String::new(), expression: "price >= 0".into(), ..Default::default() }],
            foreign_keys: vec![ForeignKeyDesign {
                name: "fk_parent".into(),
                columns: vec!["parent".into()],
                ref_schema: "main".into(),
                ref_table: "item".into(),
                ref_columns: vec!["id".into()],
                on_delete: ForeignKeyAction::Cascade,
                ..Default::default()
            }],
            indexes: vec![IndexDesign {
                name: "ix_price".into(),
                columns: vec![
                    IndexColumn { column: "price".into(), descending: true, collation: None },
                    IndexColumn { column: "lower(name)".into(), descending: false, collation: Some("BINARY".into()) },
                ],
                predicate: Some("price > 0".into()),
                ..Default::default()
            }],
            triggers: vec![TriggerDesign {
                name: "item_touch".into(),
                timing: TriggerTiming::After,
                for_each_row: true,
                on_update: true,
                update_columns: vec!["price".into()],
                when: Some("new.price <> old.price".into()),
                body: Some("UPDATE item SET n = n + 1 WHERE id = new.id;".into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), "SELECT 1").await;
        make_db(&dir.path().join("other.db"), "SELECT 1").await;
        let mut config = sample_sqlite("s", &dir.path().join("main.db").to_string_lossy());
        config.attached = vec![AttachedDatabase { alias: "other".into(), path: dir.path().join("other.db").to_string_lossy().into() }];
        (dir, open_pool(&config))
    }

    /// The design as the designer would send it back after loading: names as loaded.
    fn as_loaded(mut d: TableDesign) -> TableDesign {
        for c in &mut d.columns {
            c.original_name = Some(c.name.clone());
        }
        for x in &mut d.indexes {
            x.original_name = Some(x.name.clone());
        }
        for t in &mut d.triggers {
            t.original_name = Some(t.name.clone());
        }
        for u in &mut d.uniques {
            u.original_name = (!u.name.is_empty()).then(|| u.name.clone());
        }
        for x in &mut d.checks {
            x.original_name = (!x.name.is_empty()).then(|| x.name.clone());
        }
        for fk in &mut d.foreign_keys {
            fk.original_name = (!fk.name.is_empty()).then(|| fk.name.clone());
        }
        d
    }

    #[test]
    fn a_new_table_reads_back_as_designed() {
        let design = new_table().normalized_sqlite();
        validate(&design).unwrap();
        let plan = generate_table_ddl(None, &design).unwrap();
        let parsed = parse_create_table(&plan.statements[0]).unwrap();
        let loaded = as_loaded(design.clone());
        assert_eq!(parsed.columns, loaded.columns);
        assert_eq!((parsed.uniques, parsed.checks), (loaded.uniques, loaded.checks));
        assert_eq!(parsed.foreign_keys, loaded.foreign_keys.iter().map(|fk| ForeignKeyDesign { ref_schema: String::new(), ..fk.clone() }).collect::<Vec<_>>());
        assert_eq!(parsed.primary_key_name, design.primary_key_name);
        let index = TableDesign { indexes: vec![parse_create_index(&plan.statements[1]).unwrap()], ..Default::default() }.normalized_sqlite();
        assert_eq!(index.indexes[0], loaded.indexes[0]);
        assert_eq!(parse_create_trigger("item_touch", &plan.statements[2]), loaded.triggers[0]);
        assert!(plan.statements[0].contains("\"id\" INTEGER CONSTRAINT \"item_pk\" PRIMARY KEY AUTOINCREMENT"), "{}", plan.statements[0]);
        assert!(plan.statements[0].contains("\"n\" unsigned big int DEFAULT (1 + 1)"), "{}", plan.statements[0]);
        assert!(plan.statements[0].contains("\"added\" DEFAULT CURRENT_TIMESTAMP"), "{}", plan.statements[0]);
        assert!(plan.statements[1].starts_with("CREATE INDEX \"main\".\"ix_price\" ON \"item\" (\"price\" DESC, (lower(name)) COLLATE \"BINARY\")"), "{}", plan.statements[1]);
        // A composite key goes at the table's level, with its name.
        let mut two = new_table();
        two.columns[0].autoincrement = false;
        two.columns[1].key_order = Some(2);
        let sql = create_table_sql(&two.normalized_sqlite());
        assert!(sql.contains("CONSTRAINT \"item_pk\" PRIMARY KEY (\"id\", \"name\")"), "{sql}");
        assert_eq!(col_keys(&parse_create_table(&sql).unwrap().columns), [Some(1), Some(2), None, None, None, None, None, None]);
    }

    fn col_keys(columns: &[ColumnDesign]) -> Vec<Option<u32>> {
        columns.iter().map(|c| c.key_order).collect()
    }

    #[test]
    fn validation_follows_sqlites_rules() {
        let ok = new_table().normalized_sqlite();
        assert_eq!(validate(&ok), Ok(()));
        // No type, an unnamed check, a key column that may hold NULL: all fine in SQLite.
        assert!(!ok.columns[0].not_null);
        let bad = |f: &dyn Fn(&mut TableDesign)| {
            let mut d = ok.clone();
            f(&mut d);
            validate(&d).unwrap_err()
        };
        assert!(bad(&|d| d.columns[1].name = "ID".into()).contains("more than once"));
        assert!(bad(&|d| d.options.strict = true).contains("STRICT"));
        assert!(bad(&|d| d.columns[0].data_type = "INT".into()).contains("AUTOINCREMENT"));
        assert!(bad(&|d| d.options.without_rowid = true).contains("AUTOINCREMENT"));
        assert!(bad(&|d| d.indexes[0].name.clear()).contains("name is required"));
        assert!(bad(&|d| d.foreign_keys[0].ref_schema = "other".into()).contains("own database"));
        assert!(bad(&|d| d.triggers[0].on_insert = true).contains("one event"));
        assert!(bad(&|d| d.triggers[0].body = None).contains("statements"));
        let mut fk_to_key = ok.clone();
        fk_to_key.foreign_keys[0].ref_columns.clear();
        assert_eq!(validate(&fk_to_key), Ok(()));
    }

    #[test]
    fn direct_changes_become_statements_in_order() {
        let original = as_loaded(new_table().normalized_sqlite());
        let mut edited = original.clone();
        edited.columns[2].name = "cost".into(); // rename, which the frontend carries into objects
        edited.indexes[0].columns[0].column = "cost".into();
        edited.triggers[0].update_columns = vec!["cost".into()];
        edited.checks = original.checks.clone(); // text: SQLite rewrites it on rename
        edited.columns.remove(6); // drop `parent`, and with it the foreign key
        edited.foreign_keys.clear();
        edited.columns.push(ColumnDesign { default: Some("'x'".into()), not_null: true, ..column("tag", "TEXT") });
        edited.indexes.push(IndexDesign { name: "ix_tag".into(), columns: vec![IndexColumn { column: "tag".into(), ..Default::default() }], ..Default::default() });
        edited.triggers[0].body = Some("SELECT 1;".into());
        let plan = generate_table_ddl(Some(&original), &edited.normalized_sqlite()).unwrap();
        assert_eq!(plan.rebuild, ["the foreign keys"]);
        // Without touching the foreign key: drop `n` instead.
        let mut edited = original.clone();
        edited.columns[2].name = "cost".into();
        edited.indexes[0].columns[0].column = "cost".into();
        edited.triggers[0].update_columns = vec!["cost".into()];
        edited.columns.remove(4);
        edited.columns.push(ColumnDesign { default: Some("'x'".into()), not_null: true, ..column("tag", "TEXT") });
        edited.indexes.push(IndexDesign { name: "ix_tag".into(), columns: vec![IndexColumn { column: "tag".into(), ..Default::default() }], ..Default::default() });
        edited.triggers[0].body = Some("SELECT 1;".into());
        let plan = generate_table_ddl(Some(&original), &edited.normalized_sqlite()).unwrap();
        assert!(plan.rebuild.is_empty(), "{:?}", plan.rebuild);
        assert_eq!(
            plan.statements,
            [
                "DROP TRIGGER \"main\".\"item_touch\"",
                "ALTER TABLE \"main\".\"item\" DROP COLUMN \"n\"",
                "ALTER TABLE \"main\".\"item\" RENAME COLUMN \"price\" TO \"cost\"",
                "ALTER TABLE \"main\".\"item\" ADD COLUMN \"tag\" TEXT NOT NULL DEFAULT 'x'",
                "CREATE INDEX \"main\".\"ix_tag\" ON \"item\" (\"tag\")",
                "CREATE TRIGGER \"main\".\"item_touch\" AFTER UPDATE OF \"cost\" ON \"item\" FOR EACH ROW WHEN new.price <> old.price\nBEGIN\n  SELECT 1;\nEND",
            ]
        );
        // The renamed index is kept: SQLite renames its column itself.
        let unchanged = generate_table_ddl(Some(&original), &original.clone()).unwrap();
        assert_eq!(unchanged, Plan::default());
    }

    type Change = Box<dyn Fn(&mut TableDesign)>;

    /// Each change only a rebuild can make, with words of the reason it's given.
    fn rebuild_cases() -> Vec<(&'static str, Change)> {
        vec![
            ("type", Box::new(|d| d.columns[1].data_type = "BLOB".into())),
            ("type", Box::new(|d| d.columns[2].length = Some(12))),
            ("Not Null", Box::new(|d| d.columns[1].not_null = false)),
            ("default", Box::new(|d| d.columns[2].default = Some("1".into()))),
            ("collation", Box::new(|d| d.columns[1].collation = None)),
            ("primary key", Box::new(|d| d.columns[6].key_order = Some(2))),
            ("AUTOINCREMENT", Box::new(|d| d.columns[0].autoincrement = false)),
            ("generated", Box::new(|d| d.columns[5].generated_stored = false)),
            ("order", Box::new(|d| d.columns.swap(1, 2))),
            ("added fields go last", Box::new(|d| d.columns.insert(0, column("first", "TEXT")))),
            ("options", Box::new(|d| d.options.strict = true)),
            ("primary key's name", Box::new(|d| d.primary_key_name = None)),
            ("uniques", Box::new(|d| d.uniques.clear())),
            ("checks", Box::new(|d| d.checks[0].expression = "price > 0".into())),
            ("foreign keys", Box::new(|d| d.foreign_keys[0].on_delete = ForeignKeyAction::Restrict)),
            ("in the primary key", Box::new(|d| d.columns.push(ColumnDesign { key_order: Some(2), ..column("k", "TEXT") }))),
            ("without a default", Box::new(|d| d.columns.push(ColumnDesign { not_null: true, ..column("k", "TEXT") }))),
            ("isn't a constant", Box::new(|d| d.columns.push(ColumnDesign { default: Some("CURRENT_TIME".into()), ..column("k", "TEXT") }))),
            ("stored generated", Box::new(|d| d.columns.push(ColumnDesign { generated: Some("1".into()), generated_stored: true, ..column("k", "TEXT") }))),
        ]
    }

    #[test]
    fn every_other_change_needs_a_rebuild() {
        let original = as_loaded(new_table().normalized_sqlite());
        for (what, change) in rebuild_cases() {
            let mut edited = original.clone();
            change(&mut edited);
            let plan = generate_table_ddl(Some(&original), &edited.normalized_sqlite()).unwrap();
            assert!(plan.rebuild.iter().any(|r| r.contains(what)), "{what}: {:?}", plan.rebuild);
            assert!(plan.clone_preview()[0].starts_with("-- Rebuilds the table"), "{what}");
        }
    }

    #[tokio::test]
    async fn every_rebuild_saves_as_designed_and_keeps_the_rows() {
        for (what, change) in rebuild_cases() {
            let (_dir, pool) = pool().await;
            let original = save_table_design(&pool, None, &new_table().normalized_sqlite()).await.unwrap();
            sqlx::raw_sql("INSERT INTO item (name, price, parent) VALUES ('a', 1, NULL), ('b', 2, 1)").execute(&pool).await.unwrap();
            let before: Vec<String> = sqlx::query_scalar("SELECT id || name || price || ifnull(parent, '-') FROM item ORDER BY id").fetch_all(&pool).await.unwrap();
            let mut edited = original.clone();
            change(&mut edited);
            let edited = edited.normalized_sqlite();
            if validate(&edited).is_err() {
                continue; // the designer wouldn't send it (a STRICT table's types)
            }
            let saved = match save_table_design(&pool, Some(&original), &edited).await {
                Ok(saved) => saved,
                // A NOT NULL field with no default can't be added over rows.
                Err(e) if what == "without a default" => {
                    assert!(e.contains("NOT NULL constraint failed: item.k"), "{e}");
                    continue;
                }
                // The self-reference names `id`, which is no longer unique on its own.
                Err(e) if what == "primary key" => {
                    assert!(e.contains("foreign key mismatch") && e.contains("Nothing was changed"), "{e}");
                    continue;
                }
                Err(e) => panic!("{what}: {e}"),
            };
            // The reloaded table is the design: nothing is left to change.
            let left = generate_table_ddl(Some(&saved.normalized_sqlite()), &as_loaded(edited)).unwrap();
            assert_eq!(left, Plan::default(), "{what}");
            let after: Vec<String> = sqlx::query_scalar("SELECT id || name || price || ifnull(parent, '-') FROM item ORDER BY id").fetch_all(&pool).await.unwrap();
            assert_eq!(after, before, "{what}");
        }
    }

    impl Plan {
        fn clone_preview(&self) -> Vec<String> {
            Plan { statements: self.statements.clone(), rebuild: self.rebuild.clone() }.preview()
        }
    }

    #[test]
    fn a_change_the_generator_misses_is_an_error() {
        let original = as_loaded(new_table().normalized_sqlite());
        let mut edited = original.clone();
        edited.unmodeled = vec!["something".into()];
        assert!(generate_table_ddl(Some(&original), &edited).is_err());
        // What SQLite doesn't store isn't a change.
        let mut edited = original.clone();
        edited.comment = Some("x".into());
        edited.indexes[0].method = "btree".into();
        assert_eq!(generate_table_ddl(Some(&original), &edited).unwrap(), Plan::default());
    }

    #[tokio::test]
    async fn a_new_table_saves_and_reopens_identical() {
        let (_dir, pool) = pool().await;
        let design = new_table().normalized_sqlite();
        let saved = save_table_design(&pool, None, &design).await.unwrap().normalized_sqlite();
        assert_eq!(saved.read_only, None);
        let expected = as_loaded(design);
        assert_eq!(saved.columns, expected.columns);
        assert_eq!((&saved.uniques, &saved.checks, &saved.foreign_keys), (&expected.uniques, &expected.checks, &expected.foreign_keys));
        assert_eq!((&saved.indexes, &saved.triggers, &saved.options), (&expected.indexes, &expected.triggers, &expected.options));
        assert_eq!(saved.primary_key_name, expected.primary_key_name);
        // Opening it again changes nothing.
        assert_eq!(generate_table_ddl(Some(&saved.clone().normalized_sqlite()), &saved.normalized_sqlite()).unwrap(), Plan::default());
    }

    #[tokio::test]
    async fn direct_changes_save_and_keep_the_data() {
        let (_dir, pool) = pool().await;
        let design = new_table().normalized_sqlite();
        let original = save_table_design(&pool, None, &design).await.unwrap();
        sqlx::raw_sql("INSERT INTO item (name, price) VALUES ('a', 1.5)").execute(&pool).await.unwrap();
        let mut edited = original.clone();
        edited.columns[4].name = "count".into();
        edited.triggers[0].body = Some("UPDATE item SET count = count + 1 WHERE id = new.id;".into());
        edited.columns.push(ColumnDesign { default: Some("'x'".into()), not_null: true, ..column("tag", "TEXT") });
        edited.indexes.push(IndexDesign { name: "ix_tag".into(), columns: vec![IndexColumn { column: "tag".into(), ..Default::default() }], ..Default::default() });
        let saved = save_table_design(&pool, Some(&original.clone().normalized_sqlite()), &edited.normalized_sqlite()).await.unwrap();
        assert_eq!(saved.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name", "price", "added", "count", "double", "parent", "raw", "tag"]);
        assert_eq!(saved.indexes.len(), 2);
        let row: (String, f64, String) = sqlx::query_as("SELECT name, price, tag FROM item").fetch_one(&pool).await.unwrap();
        assert_eq!(row, ("a".into(), 1.5, "x".into()));
        sqlx::raw_sql("UPDATE item SET price = 3").execute(&pool).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count FROM item").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 3, "the re-created trigger runs");
    }

    #[tokio::test]
    async fn a_broken_trigger_or_a_rebuild_saves_nothing() {
        let (_dir, pool) = pool().await;
        let original = save_table_design(&pool, None, &new_table().normalized_sqlite()).await.unwrap();
        let before: Vec<String> = sqlx::query_scalar("SELECT sql FROM sqlite_schema ORDER BY name").fetch_all(&pool).await.unwrap();
        let mut edited = original.clone();
        edited.triggers[0].body = Some("UPDATE item SET nope = 1;".into());
        edited.columns.push(column("extra", "TEXT"));
        let e = save_table_design(&pool, Some(&original.clone().normalized_sqlite()), &edited.normalized_sqlite()).await.unwrap_err();
        assert!(e.contains("Trigger \"item_touch\" doesn't work: no such column: nope"), "{e}");
        // A rebuild with a broken trigger is undone too.
        let mut edited = original.clone();
        edited.columns[1].data_type = "BLOB".into();
        edited.triggers[0].body = Some("UPDATE item SET nope = 1;".into());
        let e = save_table_design(&pool, Some(&original.clone().normalized_sqlite()), &edited.normalized_sqlite()).await.unwrap_err();
        assert!(e.contains("Trigger \"item_touch\" doesn't work: no such column: nope"), "{e}");
        let after: Vec<String> = sqlx::query_scalar("SELECT sql FROM sqlite_schema ORDER BY name").fetch_all(&pool).await.unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn a_table_in_an_attached_database_keeps_its_objects_there() {
        let (_dir, pool) = pool().await;
        let mut design = new_table();
        design.schema = "other".into();
        design.foreign_keys[0].ref_schema = "other".into();
        let saved = save_table_design(&pool, None, &design.normalized_sqlite()).await.unwrap();
        assert_eq!((saved.indexes.len(), saved.triggers.len()), (1, 1));
        let in_main: i64 = sqlx::query_scalar("SELECT count(*) FROM main.sqlite_schema").fetch_one(&pool).await.unwrap();
        assert_eq!(in_main, 0);
        let mut edited = saved.clone();
        edited.indexes[0].name = "ix_renamed".into();
        let resaved = save_table_design(&pool, Some(&saved.clone().normalized_sqlite()), &edited.normalized_sqlite()).await.unwrap();
        assert_eq!(resaved.indexes[0].name, "ix_renamed");
        assert_eq!(resaved.foreign_keys[0].ref_schema, "other");
    }

    #[tokio::test]
    async fn tables_it_cant_change_load_read_only() {
        let (_dir, pool) = pool().await;
        sqlx::raw_sql(
            "CREATE VIRTUAL TABLE docs USING fts5(body); CREATE TABLE plain (a INTEGER PRIMARY KEY, b ANY) STRICT;
             CREATE TABLE kv (k TEXT PRIMARY KEY, v) WITHOUT ROWID; CREATE TABLE s (k TEXT PRIMARY KEY, v ANY) STRICT",
        )
            .execute(&pool)
            .await
            .unwrap();
        let docs = load_table_design(&pool, "main", "docs").await.unwrap();
        assert!(docs.read_only.as_deref().is_some_and(|r| r.contains("virtual")), "{:?}", docs.read_only);
        assert_eq!(docs.columns[0].name, "body");
        let shadow = load_table_design(&pool, "main", "docs_data").await.unwrap();
        assert!(shadow.read_only.is_some());
        let seq = load_table_design(&pool, "main", "sqlite_schema").await;
        assert!(seq.is_err() || seq.unwrap().read_only.is_some());
        let plain = load_table_design(&pool, "main", "plain").await.unwrap();
        assert_eq!(plain.read_only, None);
        assert!(plain.options.strict);
        // Their keys are NOT NULL by SQLite's rules, not their text, and still load as written.
        for table in ["kv", "s"] {
            let d = load_table_design(&pool, "main", table).await.unwrap();
            assert_eq!(d.read_only, None, "{table}");
            assert!(!d.columns[0].not_null);
        }
        assert!(generate_table_ddl(Some(&docs), &docs).is_err());
    }
}
