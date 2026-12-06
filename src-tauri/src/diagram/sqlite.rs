//! SQLite's diagram reads. Every attached database is a "schema" here, under its alias, and
//! a diagram can hold tables and views of any of them. SQLite has no OIDs: an object's id is
//! a hash of its alias and name (`object_id`), stable across runs, so a saved diagram still
//! finds its tables by name, as `diagramDrift.ts` does anyway. Foreign keys have no names in
//! the catalog either; they're read from the `CREATE TABLE` text when it gives one.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_int};
use std::ptr::{null, null_mut};

use libsqlite3_sys as ffi;
use sqlx::{AssertSqlSafe, Connection, SqliteConnection, SqlitePool};

use super::model::{
    ColumnOrigin, DiagramCandidate, DiagramColumn, DiagramDependency, DiagramForeignKey, DiagramObjectKind, DiagramStructure, DiagramTable,
    ViewColumnSource,
};
use crate::sql::{qualified, quote_ident};
use crate::sql_sqlite::{Token, lex};

fn err(e: sqlx::Error) -> String {
    match e.as_database_error() {
        Some(db) => db.message().to_string(),
        None => e.to_string(),
    }
}

/// An object's id: FNV-1a of its alias and name, cut to 53 bits so JavaScript reads it
/// exactly, and never 0 or negative (negative ids are PostgreSQL's functions).
pub fn object_id(alias: &str, name: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in alias.bytes().chain([0x1f]).chain(name.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    ((hash & ((1 << 53) - 1)) as i64).max(1)
}

/// A table or view of one of the databases.
struct Object {
    id: i64,
    alias: String,
    name: String,
    kind: DiagramObjectKind,
    without_rowid: bool,
    sql: String,
}

impl Object {
    fn candidate(&self) -> DiagramCandidate {
        DiagramCandidate { oid: self.id, schema: self.alias.clone(), name: self.name.clone(), kind: self.kind, signature: None }
    }
}

/// Every table and view of every database but `temp`, without SQLite's own (`sqlite_*`),
/// virtual tables (their columns need the module loaded) and their shadow tables.
async fn objects(conn: &mut SqliteConnection) -> Result<Vec<Object>, String> {
    let aliases: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_database_list WHERE name <> 'temp' ORDER BY seq").fetch_all(&mut *conn).await.map_err(err)?;
    let mut out = Vec::new();
    let mut seen: HashMap<i64, (String, String)> = HashMap::new();
    for alias in aliases {
        let sql = format!("SELECT name, sql FROM {}.sqlite_schema WHERE type IN ('table', 'view')", quote_ident(&alias));
        let texts: HashMap<String, Option<String>> = sqlx::query_as(AssertSqlSafe(sql)).fetch_all(&mut *conn).await.map_err(err)?.into_iter().collect();
        let rows: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT name, type, wr FROM pragma_table_list
             WHERE schema = ?1 AND type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
             ORDER BY name",
        )
        .bind(&alias)
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
        for (name, kind, without_rowid) in rows {
            let id = object_id(&alias, &name);
            if let Some((a, n)) = seen.insert(id, (alias.clone(), name.clone())) {
                return Err(format!("{a}.{n} and {alias}.{name} have the same diagram id; rename one of them to draw a diagram."));
            }
            let sql = texts.get(&name).cloned().flatten().unwrap_or_default();
            let kind = if kind == "view" { DiagramObjectKind::View } else { DiagramObjectKind::Table };
            out.push(Object { id, alias: alias.clone(), name, kind, without_rowid, sql });
        }
    }
    Ok(out)
}

/// Finds an object by name in one database, ignoring case as SQLite does.
fn find<'a>(objects: &'a [Object], alias: &str, name: &str) -> Option<&'a Object> {
    objects.iter().find(|o| o.alias.eq_ignore_ascii_case(alias) && o.name.eq_ignore_ascii_case(name))
}

pub async fn list_candidates(pool: &SqlitePool) -> Result<Vec<DiagramCandidate>, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    Ok(objects(&mut conn).await?.iter().map(Object::candidate).collect())
}

/// A column as `pragma_table_xinfo` reads it.
struct Column {
    name: String,
    data_type: String,
    not_null: bool,
    /// Position in the primary key, from 1; 0 if not in it.
    pk: i64,
}

/// Columns, without a virtual table's hidden ones. A primary key that is the rowid (one
/// column declared exactly `INTEGER`, in a rowid table) is never NULL; any other column is
/// NOT NULL only if declared so, which a WITHOUT ROWID table's key always is.
async fn columns(conn: &mut SqliteConnection, object: &Object) -> Result<Vec<Column>, String> {
    let rows: Vec<(String, String, bool, i64)> =
        sqlx::query_as("SELECT name, type, \"notnull\", pk FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid")
            .bind(&object.name)
            .bind(&object.alias)
            .fetch_all(&mut *conn)
            .await
            .map_err(err)?;
    let key_columns = rows.iter().filter(|r| r.3 > 0).count();
    Ok(rows
        .into_iter()
        .map(|(name, data_type, not_null, pk)| {
            let rowid = pk > 0 && key_columns == 1 && !object.without_rowid && data_type.eq_ignore_ascii_case("INTEGER");
            Column { name, data_type, not_null: not_null || rowid, pk }
        })
        .collect())
}

/// One foreign key as `pragma_foreign_key_list` gives it, its rows grouped.
struct PragmaKey {
    parent: String,
    from: Vec<String>,
    /// Empty when the key names no columns: it then references the parent's primary key.
    to: Vec<Option<String>>,
    on_update: String,
    on_delete: String,
}

/// A table's foreign keys in declaration order. The pragma numbers them the other way round.
async fn pragma_keys(conn: &mut SqliteConnection, object: &Object) -> Result<Vec<PragmaKey>, String> {
    let rows: Vec<(i64, String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list(?1, ?2) ORDER BY id DESC, seq",
    )
    .bind(&object.name)
    .bind(&object.alias)
    .fetch_all(&mut *conn)
    .await
    .map_err(err)?;
    let mut keys: Vec<(i64, PragmaKey)> = Vec::new();
    for (id, parent, from, to, on_update, on_delete) in rows {
        if keys.last().is_none_or(|(last, _)| *last != id) {
            keys.push((id, PragmaKey { parent, from: Vec::new(), to: Vec::new(), on_update, on_delete }));
        }
        let key = &mut keys.last_mut().expect("pushed above").1;
        key.from.push(from);
        key.to.push(to);
    }
    Ok(keys.into_iter().map(|(_, mut key)| {
        if key.to.iter().all(Option::is_none) {
            key.to.clear();
        }
        key
    }).collect())
}

/// A foreign key as the `CREATE TABLE` text declares it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeclaredKey {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub parent: String,
}

/// Words that start a column constraint; a `CONSTRAINT name` before one names it.
const CONSTRAINT_STARTS: [&str; 10] = ["PRIMARY", "NOT", "NULL", "UNIQUE", "CHECK", "DEFAULT", "COLLATE", "GENERATED", "AS", "REFERENCES"];

/// The foreign keys a `CREATE TABLE` text declares, in order, or None if it can't be read.
/// A `CONSTRAINT name` belongs to the constraint right after it only: in
/// `a INT CONSTRAINT nn NOT NULL REFERENCES p`, the key has no name.
pub(crate) fn declared_keys(sql: &str) -> Option<Vec<DeclaredKey>> {
    let tokens = lex(sql);
    let open = tokens.iter().position(|t| t.is_punct('('))?;
    // The definitions: token ranges between commas at depth 1.
    let mut definitions = Vec::new();
    let mut depth = 0;
    let mut start = open + 1;
    let mut end = None;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        if token.is_punct('(') {
            depth += 1;
        } else if token.is_punct(')') {
            depth -= 1;
            if depth == 0 {
                definitions.push(&tokens[start..i]);
                end = Some(i);
                break;
            }
        } else if depth == 1 && token.is_punct(',') {
            definitions.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    end?;

    let mut keys = Vec::new();
    for definition in definitions {
        let first = definition.first()?;
        let table_constraint = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"].iter().any(|k| first.is(k));
        let column = if table_constraint { None } else { Some(first.name()?.to_string()) };
        let mut pending: Option<String> = None;
        let mut j = usize::from(!table_constraint);
        while j < definition.len() {
            let token = &definition[j];
            if token.is_punct('(') {
                j = after_parens(definition, j)?;
                continue;
            }
            if token.is("CONSTRAINT") {
                pending = Some(definition.get(j + 1)?.name()?.to_string());
                j += 2;
                continue;
            }
            if token.is("FOREIGN") && table_constraint {
                // FOREIGN KEY (columns) REFERENCES parent
                if !definition.get(j + 1)?.is("KEY") || !definition.get(j + 2)?.is_punct('(') {
                    return None;
                }
                let close = after_parens(definition, j + 2)?;
                let columns = definition[j + 3..close - 1].iter().filter_map(Token::name).map(String::from).collect();
                if !definition.get(close)?.is("REFERENCES") {
                    return None;
                }
                let parent = definition.get(close + 1)?.name()?.to_string();
                keys.push(DeclaredKey { name: pending.take(), columns, parent });
                j = close + 2;
                continue;
            }
            if token.is("REFERENCES") {
                let parent = definition.get(j + 1)?.name()?.to_string();
                keys.push(DeclaredKey { name: pending.take(), columns: vec![column.clone()?], parent });
                j += 2;
                continue;
            }
            if CONSTRAINT_STARTS.iter().any(|k| token.is(k)) {
                pending = None;
            }
            j += 1;
        }
    }
    Some(keys)
}

/// The index just past the `)` matching the `(` at `open`.
fn after_parens(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        if token.is_punct('(') {
            depth += 1;
        } else if token.is_punct(')') {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
    }
    None
}

/// Names for a table's keys, in declaration order. A declared name is kept when the text
/// was read and agrees with the pragma; any other key gets `fk_<table>_<n>`, by position.
/// Names are made unique within the table, because a line is known by them.
fn key_names(table: &str, sql: &str, keys: &[PragmaKey]) -> Vec<(String, bool)> {
    let declared = declared_keys(sql).filter(|declared| {
        declared.len() == keys.len()
            && declared.iter().zip(keys).all(|(d, k)| {
                d.parent.eq_ignore_ascii_case(&k.parent) && d.columns.len() == k.from.len() && d.columns.iter().zip(&k.from).all(|(a, b)| a.eq_ignore_ascii_case(b))
            })
    });
    let wanted: Vec<Option<String>> = (0..keys.len()).map(|n| declared.as_ref().and_then(|d| d[n].name.clone())).collect();
    let mut used: HashSet<String> = HashSet::new();
    let mut names = vec![(String::new(), false); keys.len()];
    let mut claim = |base: String| {
        let mut name = base.clone();
        let mut n = 2;
        while !used.insert(name.to_lowercase()) {
            name = format!("{base}_{n}");
            n += 1;
        }
        name
    };
    // Declared names first, so a generated one gives way to them.
    for (n, name) in wanted.iter().enumerate() {
        if let Some(name) = name {
            names[n] = (claim(name.clone()), false);
        }
    }
    for (n, name) in wanted.iter().enumerate() {
        if name.is_none() {
            names[n] = (claim(format!("fk_{table}_{}", n + 1)), true);
        }
    }
    names
}

/// PostgreSQL's `confupdtype` / `confdeltype` codes, which the frontend reads.
fn rule_code(rule: &str) -> String {
    match rule.to_ascii_uppercase().as_str() {
        "RESTRICT" => "r",
        "CASCADE" => "c",
        "SET NULL" => "n",
        "SET DEFAULT" => "d",
        _ => "a",
    }
    .into()
}

/// The unique index that keeps a parent to one child: one whose columns are all among the
/// key's, as on PostgreSQL. A partial index or one on an expression proves nothing. The
/// primary key comes first, then the fewest columns.
async fn unique_via(conn: &mut SqliteConnection, object: &Object, columns: &[Column], key: &[String]) -> Result<Option<String>, String> {
    let has = |name: &str| key.iter().any(|k| k.eq_ignore_ascii_case(name));
    let primary: Vec<&Column> = columns.iter().filter(|c| c.pk > 0).collect();
    let rowid_key = primary.len() == 1 && !object.without_rowid && primary[0].data_type.eq_ignore_ascii_case("INTEGER");
    if rowid_key && has(&primary[0].name) {
        return Ok(Some("PRIMARY KEY".into()));
    }
    let indexes: Vec<(String, String)> = sqlx::query_as("SELECT name, origin FROM pragma_index_list(?1, ?2) WHERE \"unique\" AND NOT partial")
        .bind(&object.name)
        .bind(&object.alias)
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
    let mut found: Vec<(bool, usize, String)> = Vec::new();
    for (index, origin) in indexes {
        let names: Vec<Option<String>> = sqlx::query_scalar("SELECT name FROM pragma_index_info(?1, ?2) ORDER BY seqno")
            .bind(&index)
            .bind(&object.alias)
            .fetch_all(&mut *conn)
            .await
            .map_err(err)?;
        let Some(names) = names.into_iter().collect::<Option<Vec<String>>>() else { continue };
        if names.is_empty() || !names.iter().all(|n| has(n)) {
            continue;
        }
        let label = match origin.as_str() {
            "pk" => "PRIMARY KEY".to_string(),
            "u" => format!("UNIQUE ({})", names.join(", ")),
            _ => index,
        };
        found.push((origin != "pk", names.len(), label));
    }
    found.sort();
    Ok(found.into_iter().next().map(|(_, _, label)| label))
}

/// The tables and views a view's `CREATE VIEW` text reads, as (database, name): the names
/// after FROM and JOIN and after commas in a FROM list, at any depth. Table-valued functions
/// and the query's own CTEs aren't sources.
pub(crate) fn view_reads(sql: &str) -> Vec<(Option<String>, String)> {
    let tokens = lex(sql);
    // The query starts after the head's AS: CREATE VIEW name [(columns)] AS …
    let mut depth = 0;
    let mut body = tokens.len();
    for (i, token) in tokens.iter().enumerate() {
        if token.is_punct('(') {
            depth += 1;
        } else if token.is_punct(')') {
            depth -= 1;
        } else if depth == 0 && token.is("AS") {
            body = i + 1;
            break;
        }
    }
    let tokens = &tokens[body.min(tokens.len())..];
    let ctes = cte_names(tokens);

    const ENDS_FROM: [&str; 13] = ["WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "WINDOW", "UNION", "EXCEPT", "INTERSECT", "SELECT", "VALUES", "RETURNING", "WITH"];
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    // Whether each open parenthesis level is in a FROM clause.
    let mut in_from = vec![false];
    let mut expect = false;
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        if token.is_punct('(') {
            in_from.push(false);
            expect = false;
        } else if token.is_punct(')') {
            if in_from.len() > 1 {
                in_from.pop();
            }
            expect = false;
        } else if token.is("FROM") && !(i > 0 && tokens[i - 1].is("DISTINCT")) {
            *in_from.last_mut().expect("never empty") = true;
            expect = true;
        } else if token.is("JOIN") {
            expect = true;
        } else if token.is_punct(',') {
            expect = *in_from.last().expect("never empty");
        } else if ENDS_FROM.iter().any(|k| token.is(k)) {
            *in_from.last_mut().expect("never empty") = false;
            expect = false;
        } else if expect && let Some(first) = token.name() {
            expect = false;
            let (database, name, next) = match (tokens.get(i + 1), tokens.get(i + 2).and_then(Token::name)) {
                (Some(dot), Some(second)) if dot.is_punct('.') => (Some(first.to_string()), second.to_string(), i + 3),
                _ => (None, first.to_string(), i + 1),
            };
            let function = tokens.get(next).is_some_and(|t| t.is_punct('('));
            let cte = database.is_none() && ctes.iter().any(|c| c.eq_ignore_ascii_case(&name));
            if !function && !cte && !out.iter().any(|(d, n)| d == &database && n == &name) {
                out.push((database, name));
            }
            i = next;
            continue;
        } else {
            expect = false;
        }
        i += 1;
    }
    out
}

/// Names a WITH clause defines: `name [(columns)] AS [[NOT] MATERIALIZED] (`.
fn cte_names(tokens: &[Token]) -> Vec<String> {
    let mut names = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        if !token.is("AS") {
            continue;
        }
        let mut next = i + 1;
        if tokens.get(next).is_some_and(|t| t.is("NOT")) {
            next += 1;
        }
        if tokens.get(next).is_some_and(|t| t.is("MATERIALIZED")) {
            next += 1;
        }
        if !tokens.get(next).is_some_and(|t| t.is_punct('(')) || i == 0 {
            continue;
        }
        let mut before = i - 1;
        if tokens[before].is_punct(')') {
            // Back over the column list to its `(`.
            let mut depth = 0;
            loop {
                if tokens[before].is_punct(')') {
                    depth += 1;
                } else if tokens[before].is_punct('(') {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                if before == 0 {
                    break;
                }
                before -= 1;
            }
            if before == 0 {
                continue;
            }
            before -= 1;
        }
        if let Some(name) = tokens[before].name() {
            names.push(name.to_string());
        }
    }
    names
}

/// The objects a view reads, among `objects`. An unqualified name is the view's own
/// database's, which is where SQLite looks for it.
fn view_sources_of<'a>(view: &Object, objects: &'a [Object]) -> Vec<&'a Object> {
    view_reads(&view.sql)
        .into_iter()
        .filter_map(|(database, name)| find(objects, database.as_deref().unwrap_or(&view.alias), &name))
        .filter(|source| source.id != view.id)
        .collect()
}

/// A key's parent, if it's in the child's database. SQLite resolves a key there.
fn parent_of<'a>(child: &Object, key: &PragmaKey, objects: &'a [Object]) -> Option<&'a Object> {
    find(objects, &child.alias, &key.parent).filter(|p| p.kind == DiagramObjectKind::Table)
}

/// Why a key has no parent table: what Properties says.
fn missing_parent(name: &str, child: &Object, key: &PragmaKey, objects: &[Object]) -> String {
    match find(objects, &child.alias, &key.parent) {
        Some(view) => format!("Foreign key {name} references {}, which is a view, not a table.", view.name),
        None => format!("Foreign key {name} references {}, which doesn't exist.", key.parent),
    }
}

pub async fn load_structure(pool: &SqlitePool, ids: &[i64]) -> Result<DiagramStructure, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    // One read transaction, so every read sees the same schema.
    let mut tx = conn.begin().await.map_err(err)?;
    let objects = objects(&mut tx).await?;
    let wanted: HashSet<i64> = ids.iter().copied().collect();
    let chosen: Vec<&Object> = objects.iter().filter(|o| wanted.contains(&o.id)).collect();
    let enforced: bool = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&mut *tx).await.map_err(err)?;

    let mut tables = Vec::new();
    let mut read: HashMap<i64, Vec<Column>> = HashMap::new();
    for object in &chosen {
        let mut notes = Vec::new();
        let columns = match columns(&mut tx, object).await {
            Ok(columns) => columns,
            Err(e) => {
                notes.push(format!("Its columns couldn't be read: {e}"));
                Vec::new()
            }
        };
        tables.push(DiagramTable {
            oid: object.id,
            schema: object.alias.clone(),
            name: object.name.clone(),
            kind: object.kind,
            signature: None,
            comment: None,
            columns: columns.iter().map(|c| DiagramColumn { name: c.name.clone(), data_type: c.data_type.clone(), not_null: c.not_null, primary_key: c.pk > 0, comment: None }).collect(),
            notes,
        });
        read.insert(object.id, columns);
    }

    let mut foreign_keys = Vec::new();
    for (index, child) in chosen.iter().enumerate() {
        if child.kind != DiagramObjectKind::Table {
            continue;
        }
        let keys = pragma_keys(&mut tx, child).await?;
        let names = key_names(&child.name, &child.sql, &keys);
        for (n, (key, (name, unnamed))) in keys.iter().zip(names).enumerate() {
            let Some(parent) = parent_of(child, key, &objects) else {
                tables[index].notes.push(missing_parent(&name, child, key, &objects));
                continue;
            };
            let parent_columns = match read.get(&parent.id) {
                Some(columns) => columns,
                None => continue, // Not on the diagram.
            };
            let to: Vec<String> = if key.to.is_empty() {
                let mut primary: Vec<&Column> = parent_columns.iter().filter(|c| c.pk > 0).collect();
                primary.sort_by_key(|c| c.pk);
                primary.into_iter().map(|c| c.name.clone()).collect()
            } else {
                key.to.iter().map(|c| c.clone().unwrap_or_default()).collect()
            };
            let resolved: Option<Vec<String>> = to.iter().map(|c| parent_columns.iter().find(|p| p.name.eq_ignore_ascii_case(c)).map(|p| p.name.clone())).collect();
            let child_columns = &read[&child.id];
            let from: Option<Vec<String>> =
                key.from.iter().map(|c| child_columns.iter().find(|p| p.name.eq_ignore_ascii_case(c)).map(|p| p.name.clone())).collect();
            let (Some(parent_names), Some(child_names)) = (resolved.filter(|r| r.len() == key.from.len()), from) else {
                tables[index].notes.push(format!("Foreign key {name} doesn't match the columns of {}.", parent.name));
                continue;
            };
            let requires = child_names.iter().all(|c| child_columns.iter().any(|p| &p.name == c && p.not_null));
            foreign_keys.push(DiagramForeignKey {
                oid: object_id(&child.alias, &format!("{}\u{1f}fk\u{1f}{}", child.name, n + 1)),
                name,
                child_oid: child.id,
                parent_oid: parent.id,
                unique_via: unique_via(&mut tx, child, child_columns, &child_names).await?,
                child_columns: child_names,
                parent_columns: parent_names,
                child_partition: None,
                parent_partition: None,
                match_type: "s".into(),
                on_update: rule_code(&key.on_update),
                on_delete: rule_code(&key.on_delete),
                child_requires_parent: requires,
                validated: true,
                enforced: true,
                unnamed,
            });
        }
    }

    let mut dependencies = Vec::new();
    for view in chosen.iter().filter(|o| o.kind == DiagramObjectKind::View) {
        for source in view_sources_of(view, &objects) {
            if wanted.contains(&source.id) {
                dependencies.push(DiagramDependency { dependent_oid: view.id, source_oid: source.id });
            }
        }
    }
    tx.rollback().await.map_err(err)?;
    Ok(DiagramStructure { tables, foreign_keys, dependencies, foreign_keys_enforced: Some(enforced) })
}

/// Objects one foreign key or one view dependency away from these, either way.
pub async fn related_tables(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<i64>, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    let mut tx = conn.begin().await.map_err(err)?;
    let objects = objects(&mut tx).await?;
    let wanted: HashSet<i64> = ids.iter().copied().collect();
    let mut related = HashSet::new();
    let mut link = |a: i64, b: i64| {
        if wanted.contains(&a) && !wanted.contains(&b) {
            related.insert(b);
        }
        if wanted.contains(&b) && !wanted.contains(&a) {
            related.insert(a);
        }
    };
    for object in &objects {
        match object.kind {
            DiagramObjectKind::Table => {
                for key in pragma_keys(&mut tx, object).await? {
                    if let Some(parent) = parent_of(object, &key, &objects) {
                        link(object.id, parent.id);
                    }
                }
            }
            _ => {
                for source in view_sources_of(object, &objects) {
                    link(object.id, source.id);
                }
            }
        }
    }
    tx.rollback().await.map_err(err)?;
    let mut related: Vec<i64> = related.into_iter().collect();
    related.sort_unstable();
    Ok(related)
}

/// Which table columns a view's columns come from, as SQLite reports them when the view's
/// query is prepared (through any views between). Prepared through the raw handle, because
/// sqlx folds an attached database into the table's name.
pub async fn view_sources(pool: &SqlitePool, id: i64) -> Result<Vec<ViewColumnSource>, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    let objects = objects(&mut conn).await?;
    let view = objects.iter().find(|o| o.id == id && o.kind == DiagramObjectKind::View).ok_or("The view no longer exists.")?;
    let sql = format!("SELECT * FROM {}", qualified(&view.alias, &view.name));
    let mut handle = conn.lock_handle().await.map_err(err)?;
    let db = handle.as_raw_handle().as_ptr();
    let text = |p: *const c_char| (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned());
    // SAFETY: the handle is locked, so the connection is open and idle; `sql` outlives the
    // call and its length is given; the statement is finalized before returning.
    unsafe {
        let mut stmt = null_mut();
        let mut tail: *const c_char = null();
        if ffi::sqlite3_prepare_v2(db, sql.as_ptr().cast(), sql.len() as c_int, &mut stmt, &mut tail) != ffi::SQLITE_OK {
            return Err(text(ffi::sqlite3_errmsg(db)).unwrap_or_default());
        }
        let mut out = Vec::new();
        for i in 0..ffi::sqlite3_column_count(stmt) {
            let column = text(ffi::sqlite3_column_name(stmt, i)).unwrap_or_default();
            let database = text(ffi::sqlite3_column_database_name(stmt, i));
            let table = text(ffi::sqlite3_column_table_name(stmt, i));
            let origin = text(ffi::sqlite3_column_origin_name(stmt, i));
            let source = match (database, table, origin) {
                (Some(schema), Some(relation), Some(column)) => Some(ColumnOrigin { schema, relation, column: Some(column) }),
                _ => None,
            };
            out.push(ViewColumnSource { column, source });
        }
        ffi::sqlite3_finalize(stmt);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::model::{AttachedDatabase, sample_sqlite};
    use crate::connections::sqlite::{pool, tests::make_db};

    async fn fixture() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        make_db(
            &dir.path().join("main.db"),
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, a TEXT NOT NULL, b TEXT NOT NULL, UNIQUE (a, b));
             CREATE TABLE child (
                 x INT CONSTRAINT nn NOT NULL REFERENCES parent,
                 y TEXT, z TEXT,
                 w INT CONSTRAINT to_self REFERENCES child (x),
                 CONSTRAINT by_ab FOREIGN KEY (y, z) REFERENCES Parent (a, b) ON DELETE CASCADE,
                 FOREIGN KEY (y) REFERENCES missing (q)
             );
             CREATE TABLE one_to_one (pid INTEGER NOT NULL UNIQUE REFERENCES parent (id), note);
             CREATE TABLE partial_unique (pid INTEGER REFERENCES parent);
             CREATE UNIQUE INDEX partial_pid ON partial_unique (pid) WHERE pid > 0;
             CREATE TABLE twice (p1 INT CONSTRAINT dup REFERENCES parent, p2 INT CONSTRAINT dup REFERENCES parent, p3 INT REFERENCES parent,
                 p4 INT CONSTRAINT fk_twice_3 REFERENCES parent);
             CREATE VIEW parent_names AS WITH t AS (SELECT * FROM child) SELECT p.a, t.y, p.a || 'x' AS e FROM parent p JOIN t ON t.x = p.id;
             CREATE VIEW on_view AS SELECT a FROM parent_names, json_each('[1]');",
        )
        .await;
        make_db(
            &dir.path().join("other.db"),
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parent);
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE VIEW big_orders AS SELECT o.id AS order_id FROM orders o;",
        )
        .await;
        let mut config = sample_sqlite("s", &dir.path().join("main.db").to_string_lossy());
        config.attached = vec![AttachedDatabase { alias: "other".into(), path: dir.path().join("other.db").to_string_lossy().into() }];
        (dir, pool(&config))
    }

    fn id(candidates: &[DiagramCandidate], schema: &str, name: &str) -> i64 {
        candidates.iter().find(|c| c.schema == schema && c.name == name).unwrap_or_else(|| panic!("{schema}.{name}")).oid
    }

    #[test]
    fn ids_are_stable_positive_and_safe_in_javascript() {
        let id = object_id("main", "orders");
        assert_eq!(id, object_id("main", "orders"));
        assert_eq!(id, 2_693_743_626_230_044, "the same across runs and builds");
        assert!(id > 0 && id < (1 << 53));
        assert_ne!(id, object_id("other", "orders"));
        assert_ne!(object_id("ma", "inorders"), object_id("main", "orders"), "the separator keeps the parts apart");
    }

    #[test]
    fn declared_keys_are_read_with_their_names() {
        let keys = declared_keys(
            "CREATE TABLE \"c t\" (a INT CONSTRAINT nn NOT NULL REFERENCES p, b INT CONSTRAINT named REFERENCES [p] (id) ON DELETE SET NULL,
             c VARCHAR(10) DEFAULT (1) CHECK (c > 0) REFERENCES q, CONSTRAINT tk FOREIGN KEY (a, \"b\") REFERENCES r (x, y), FOREIGN KEY (c) REFERENCES s,
             CONSTRAINT pk PRIMARY KEY (a))",
        )
        .unwrap();
        let summary: Vec<(Option<&str>, Vec<&str>, &str)> =
            keys.iter().map(|k| (k.name.as_deref(), k.columns.iter().map(String::as_str).collect(), k.parent.as_str())).collect();
        assert_eq!(
            summary,
            [
                (None, vec!["a"], "p"),
                (Some("named"), vec!["b"], "p"),
                (None, vec!["c"], "q"),
                (Some("tk"), vec!["a", "b"], "r"),
                (None, vec!["c"], "s"),
            ]
        );
        assert_eq!(declared_keys("CREATE TABLE t (a"), None);
    }

    #[test]
    fn a_views_sources_are_read_from_its_sql() {
        let reads = |sql: &str| view_reads(sql).into_iter().map(|(d, n)| (d.unwrap_or_default(), n)).collect::<Vec<_>>();
        let pairs = |v: &[(&str, &str)]| v.iter().map(|(d, n)| (d.to_string(), n.to_string())).collect::<Vec<_>>();
        assert_eq!(
            reads("CREATE VIEW v (a, b) AS SELECT * FROM a JOIN \"b c\" ON a.id = \"b c\".id LEFT JOIN other.d AS dd USING (id), e, (SELECT 1 FROM f) g WHERE x IN (SELECT y FROM h)"),
            pairs(&[("", "a"), ("", "b c"), ("other", "d"), ("", "e"), ("", "f"), ("", "h")])
        );
        assert_eq!(
            reads("CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r), s AS MATERIALIZED (SELECT * FROM t) SELECT * FROM r, s, [u]"),
            pairs(&[("", "t"), ("", "u")])
        );
        assert_eq!(reads("CREATE VIEW v AS SELECT * FROM json_each('[]'), generate_series(1, 2) JOIN t"), pairs(&[("", "t")]));
        assert_eq!(reads("CREATE VIEW \"from\" AS SELECT \"select\".a FROM \"select\""), pairs(&[("", "select")]));
        assert_eq!(reads("CREATE VIEW v AS SELECT a IS DISTINCT FROM b, c, d FROM t"), pairs(&[("", "t")]));
    }

    #[tokio::test]
    async fn candidates_cover_every_database() {
        let (_dir, pool) = fixture().await;
        let candidates = list_candidates(&pool).await.unwrap();
        let names: Vec<(&str, &str, DiagramObjectKind)> = candidates.iter().map(|c| (c.schema.as_str(), c.name.as_str(), c.kind)).collect();
        assert!(names.contains(&("main", "parent", DiagramObjectKind::Table)));
        assert!(names.contains(&("main", "parent_names", DiagramObjectKind::View)));
        assert!(names.contains(&("other", "parent", DiagramObjectKind::Table)));
        assert!(names.contains(&("other", "big_orders", DiagramObjectKind::View)));
        assert!(!names.iter().any(|(_, n, _)| n.starts_with("sqlite_")));
        assert_eq!(id(&candidates, "other", "orders"), object_id("other", "orders"));
    }

    #[tokio::test]
    async fn foreign_keys_are_named_and_marked() {
        let (_dir, pool) = fixture().await;
        let candidates = list_candidates(&pool).await.unwrap();
        let ids: Vec<i64> = ["parent", "child", "one_to_one", "partial_unique", "twice"].iter().map(|n| id(&candidates, "main", n)).collect();
        let structure = load_structure(&pool, &ids).await.unwrap();
        assert_eq!(structure.foreign_keys_enforced, Some(true));
        let child = structure.tables.iter().find(|t| t.name == "child").unwrap();
        assert_eq!(child.notes, ["Foreign key fk_child_4 references missing, which doesn't exist."]);
        let x = child.columns.iter().find(|c| c.name == "x").unwrap();
        assert!(x.not_null && x.data_type == "INT");

        let key = |table: &str, name: &str| {
            let table = id(&candidates, "main", table);
            structure.foreign_keys.iter().find(|k| k.child_oid == table && k.name == name).unwrap_or_else(|| panic!("{name}: {:?}", structure.foreign_keys))
        };
        // The constraint name on x belongs to its NOT NULL; the key has none.
        let to_parent = key("child", "fk_child_1");
        assert!(to_parent.unnamed && to_parent.child_requires_parent);
        assert_eq!((to_parent.parent_columns.as_slice(), to_parent.unique_via.as_deref()), (&["id".to_string()][..], None));
        let self_key = key("child", "to_self");
        assert!(!self_key.unnamed && !self_key.child_requires_parent);
        assert_eq!(self_key.parent_oid, self_key.child_oid);
        let by_ab = key("child", "by_ab");
        assert_eq!((by_ab.child_columns.as_slice(), by_ab.parent_columns.as_slice()), (&["y".to_string(), "z".to_string()][..], &["a".to_string(), "b".to_string()][..]));
        assert_eq!((by_ab.on_delete.as_str(), by_ab.on_update.as_str(), by_ab.match_type.as_str()), ("c", "a", "s"));

        assert_eq!(key("one_to_one", "fk_one_to_one_1").unique_via.as_deref(), Some("UNIQUE (pid)"));
        assert_eq!(key("partial_unique", "fk_partial_unique_1").unique_via, None, "a partial index proves nothing");
        let twice: Vec<&str> = structure.foreign_keys.iter().filter(|k| k.child_oid == id(&candidates, "main", "twice")).map(|k| k.name.as_str()).collect();
        // Declared names first: the third key's made-up name gives way to the fourth's.
        assert_eq!(twice, ["dup", "dup_2", "fk_twice_3_2", "fk_twice_3"]);
    }

    #[tokio::test]
    async fn a_broken_view_or_key_is_a_note_and_the_rest_loads() {
        let (_dir, pool) = fixture().await;
        let mut conn = pool.acquire().await.unwrap();
        // legacy_alter_table lets the drop leave the view behind, as an older file can have it.
        sqlx::raw_sql(
            "CREATE TABLE gone (g); CREATE VIEW reads_gone AS SELECT g FROM gone;
             PRAGMA legacy_alter_table = ON; DROP TABLE gone; PRAGMA legacy_alter_table = OFF;
             CREATE TABLE to_view (n INT REFERENCES parent_names);",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        drop(conn);
        let candidates = list_candidates(&pool).await.unwrap();
        let [parent, child, broken, to_view] = ["parent", "child", "reads_gone", "to_view"].map(|n| id(&candidates, "main", n));
        let structure = load_structure(&pool, &[parent, child, broken, to_view]).await.unwrap();
        let note = |oid: i64| structure.tables.iter().find(|t| t.oid == oid).unwrap().notes.clone();
        assert!(note(broken)[0].starts_with("Its columns couldn't be read"), "{:?}", note(broken));
        assert_eq!(note(to_view), ["Foreign key fk_to_view_1 references parent_names, which is a view, not a table."]);
        assert!(structure.foreign_keys.iter().any(|k| k.child_oid == child && k.parent_oid == parent), "the rest still loads");
    }

    #[tokio::test]
    async fn keys_and_views_stay_in_their_database() {
        let (_dir, pool) = fixture().await;
        let candidates = list_candidates(&pool).await.unwrap();
        let orders = id(&candidates, "other", "orders");
        let other_parent = id(&candidates, "other", "parent");
        let main_parent = id(&candidates, "main", "parent");
        let big_orders = id(&candidates, "other", "big_orders");
        let structure = load_structure(&pool, &[orders, other_parent, main_parent, big_orders]).await.unwrap();
        assert_eq!(structure.foreign_keys.len(), 1);
        assert_eq!((structure.foreign_keys[0].child_oid, structure.foreign_keys[0].parent_oid), (orders, other_parent));
        assert_eq!(structure.dependencies.len(), 1);
        assert_eq!((structure.dependencies[0].dependent_oid, structure.dependencies[0].source_oid), (big_orders, orders));

        let related = related_tables(&pool, &[orders]).await.unwrap();
        assert_eq!(related, { let mut v = vec![other_parent, big_orders]; v.sort_unstable(); v });
    }

    #[tokio::test]
    async fn views_draw_lines_to_what_they_read() {
        let (_dir, pool) = fixture().await;
        let candidates = list_candidates(&pool).await.unwrap();
        let [parent, child, names, on_view] = ["parent", "child", "parent_names", "on_view"].map(|n| id(&candidates, "main", n));
        let structure = load_structure(&pool, &[parent, child, names, on_view]).await.unwrap();
        let lines: HashSet<(i64, i64)> = structure.dependencies.iter().map(|d| (d.dependent_oid, d.source_oid)).collect();
        assert_eq!(lines, HashSet::from([(names, parent), (names, child), (on_view, names)]));
    }

    #[tokio::test]
    async fn a_views_columns_trace_to_tables_in_any_database() {
        let (_dir, pool) = fixture().await;
        let candidates = list_candidates(&pool).await.unwrap();
        let sources = view_sources(&pool, id(&candidates, "other", "big_orders")).await.unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].column, "order_id");
        let origin = sources[0].source.as_ref().unwrap();
        assert_eq!((origin.schema.as_str(), origin.relation.as_str(), origin.column.as_deref()), ("other", "orders", Some("id")));

        let sources = view_sources(&pool, id(&candidates, "main", "on_view")).await.unwrap();
        let origin = sources[0].source.as_ref().unwrap();
        assert_eq!((origin.relation.as_str(), origin.column.as_deref()), ("parent", Some("a")), "through the view between");
        let sources = view_sources(&pool, id(&candidates, "main", "parent_names")).await.unwrap();
        assert!(sources[2].source.is_none(), "an expression has no origin");
    }
}
