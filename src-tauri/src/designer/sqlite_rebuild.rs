//! SQLite's table rebuild, for the changes `ALTER TABLE` can't make. It follows the
//! procedure of SQLite's `ALTER TABLE` page ("Making Other Kinds Of Table Schema
//! Changes"): with foreign key enforcement off, one transaction creates the new table,
//! copies the rows, drops the old table and renames the new one into its place, then
//! creates the indexes, triggers and dependent views again, and checks the keys.

use std::collections::HashSet;

use sqlx::pool::PoolConnection;
use sqlx::{AssertSqlSafe, Sqlite, SqliteConnection, SqlitePool};

use super::model::TableDesign;
use super::sqlite::{
    broken_triggers, comparable_index, comparable_trigger, create_index_sql, create_table_sql, create_trigger_sql, load_on, renamed, renames,
};
use super::view_sqlite::{begin_immediate, broken_triggers as broken_triggers_on, end_write, err, prepare_error, qualify_trigger};
use crate::sql::{qualified, quote_ident};
use crate::sql_sqlite::{Token, lex};

/// The new table's name while both exist.
fn temp_name(table: &str) -> String {
    format!("huxdb_new_{table}")
}

/// The statements of a rebuild that don't depend on the database.
#[derive(Debug)]
struct Steps {
    /// Field renames, made on the old table first so SQLite rewrites what refers to them.
    renames: Vec<String>,
    create: String,
    /// `None` when no row can be carried over (a WITHOUT ROWID table keeping no field).
    copy: Option<String>,
    drop: String,
    rename: String,
    /// The table's indexes and triggers.
    objects: Vec<String>,
}

/// The field that is the rowid, if the table has one: the single INTEGER key field.
fn rowid_alias(design: &TableDesign) -> Option<&str> {
    let mut keys = design.columns.iter().filter(|c| c.key_order.is_some());
    match (keys.next(), keys.next()) {
        (Some(c), None) if !design.options.without_rowid && c.data_type.eq_ignore_ascii_case("INTEGER") => Some(&c.name),
        _ => None,
    }
}

fn steps(original: &TableDesign, edited: &TableDesign) -> Steps {
    let schema = &edited.schema;
    let table = &original.name;
    let temp = temp_name(table);
    let map = renames(original, edited);
    let old = qualified(schema, table);
    let new = qualified(schema, &temp);
    let renames = original
        .columns
        .iter()
        .filter_map(|o| map.get(&o.name).filter(|to| **to != o.name).map(|to| (o, to)))
        .map(|(o, to)| format!("ALTER TABLE {old} RENAME COLUMN {} TO {}", quote_ident(&o.name), quote_ident(to)))
        .collect();

    // Kept fields keep their values; after the renames each has its new name in both
    // tables. New fields take their defaults, and generated ones compute themselves.
    let mut copied: Vec<String> = edited
        .columns
        .iter()
        .filter(|c| c.generated.is_none() && c.original_name.as_ref().is_some_and(|o| map.contains_key(o)))
        .map(|c| c.name.clone())
        .collect();
    // The rowid carries over too, so rows keep their ids, unless a kept field is it.
    let named_rowid = |d: &TableDesign| d.columns.iter().any(|c| ["rowid", "_rowid_", "oid"].iter().any(|r| c.name.eq_ignore_ascii_case(r)));
    let alias_copied = rowid_alias(edited).is_some_and(|a| copied.iter().any(|c| c == a));
    let with_rowid = !original.options.without_rowid && !edited.options.without_rowid && !alias_copied && !named_rowid(original) && !named_rowid(edited);
    let mut columns: Vec<String> = copied.iter().map(|c| quote_ident(c)).collect();
    if with_rowid {
        columns.push("rowid".into());
        copied.push("rowid".into());
    }
    let copy = (!columns.is_empty()).then(|| {
        let list = columns.join(", ");
        format!("INSERT INTO {new} ({list}) SELECT {list} FROM {old}")
    });

    let temp_design = TableDesign { name: temp.clone(), ..edited.clone() };
    let named = TableDesign { name: table.clone(), ..edited.clone() };
    let mut objects: Vec<String> = named.indexes.iter().map(|x| create_index_sql(&named, x)).collect();
    objects.extend(named.triggers.iter().map(|t| create_trigger_sql(&named, t)));
    Steps {
        renames,
        create: create_table_sql(&temp_design),
        copy,
        drop: format!("DROP TABLE {old}"),
        rename: format!("ALTER TABLE {new} RENAME TO {}", quote_ident(table)),
        objects,
    }
}

/// SQL Preview's text for a rebuild: its statements, with comments where the database
/// decides what runs (dependent views and triggers, the key check).
pub fn preview(original: &TableDesign, edited: &TableDesign, reasons: &[String]) -> Vec<String> {
    let s = steps(original, edited);
    let mut head = String::from("-- Rebuilds the table, since SQLite's ALTER TABLE can't change:");
    for reason in reasons {
        head.push_str("\n--   ");
        head.push_str(reason);
    }
    head.push_str("\n-- Foreign key enforcement is off while it runs; the keys are checked before it commits.");
    let mut out = vec![head];
    if !s.renames.is_empty() {
        out.extend(s.renames);
        out.push("-- Checks, indexes and triggers left as they were are then written as SQLite stores them after the renames.".into());
    }
    out.push(s.create);
    out.push(match s.copy {
        Some(copy) => copy,
        None => "-- No field is kept, so no row can be carried over.".into(),
    });
    out.push(format!("-- Views and other tables' triggers that name \"{}\" are dropped here, and created again at the end.", original.name));
    out.push(s.drop);
    out.push(s.rename);
    out.extend(s.objects);
    if edited.columns.iter().any(|c| c.autoincrement) {
        out.push("-- AUTOINCREMENT's counter carries over.".into());
    }
    out
}

/// The edited design with the text SQLite stores after the renames for what the user
/// didn't change: SQLite rewrote it (a check or index expression, a trigger's body) to
/// the new field names, and the text the designer holds still has the old ones.
fn with_stored_text(original: &TableDesign, edited: &TableDesign, stored: &TableDesign) -> TableDesign {
    let before = renamed(original, &renames(original, edited));
    let mut d = edited.clone();
    for c in &mut d.columns {
        let o = c.original_name.as_ref().and_then(|o| original.columns.iter().find(|oc| &oc.name == o));
        let s = stored.columns.iter().find(|sc| sc.name == c.name);
        if let (Some(o), Some(s)) = (o, s)
            && (&c.default, &c.generated) == (&o.default, &o.generated)
        {
            c.default = s.default.clone();
            c.generated = s.generated.clone();
        }
    }
    if before.checks.len() == stored.checks.len() {
        for (i, check) in d.checks.iter_mut().enumerate() {
            if before.checks.get(i) == Some(check) {
                *check = stored.checks[i].clone();
            }
        }
    }
    for x in &mut d.indexes {
        let kept = before.indexes.iter().find(|b| Some(&b.name) == x.original_name.as_ref() && b.name == x.name);
        if let Some(b) = kept.filter(|b| comparable_index(b) == comparable_index(x))
            && let Some(s) = stored.indexes.iter().find(|s| s.name == b.name)
        {
            *x = s.clone();
        }
    }
    for t in &mut d.triggers {
        let kept = before.triggers.iter().find(|b| Some(&b.name) == t.original_name.as_ref() && b.name == t.name);
        if let Some(b) = kept.filter(|b| comparable_trigger(b) == comparable_trigger(t))
            && let Some(s) = stored.triggers.iter().find(|s| s.name == b.name)
        {
            *t = s.clone();
        }
    }
    d
}

/// A view or another table's trigger that names the table, which the rebuild drops and
/// creates again from its text.
#[derive(Debug)]
pub(super) struct Dependent {
    kind: &'static str,
    name: String,
    /// The table or view a trigger is on.
    on: String,
    sql: String,
    /// A trigger on a view that is itself a dependent: dropping the view drops it.
    on_dropped_view: bool,
}

/// Whether the text names any of `names` (lower-cased).
fn names_any(sql: &str, names: &HashSet<String>) -> bool {
    lex(sql).iter().any(|t| matches!(t, Token::Word(n) | Token::Name(n) if names.contains(&n.to_ascii_lowercase())))
}

/// The database's views that name the table or such a view, and the triggers on other
/// tables or on those views that name any of them. Conservative: a view that only mentions
/// a name (in a string, say) is dropped and created again unchanged.
pub(super) async fn dependents(conn: &mut SqliteConnection, schema: &str, table: &str) -> Result<Vec<Dependent>, String> {
    let sql = format!("SELECT type, name, tbl_name, sql FROM {}.sqlite_schema WHERE type IN ('view', 'trigger') AND sql IS NOT NULL ORDER BY rowid", quote_ident(schema));
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(AssertSqlSafe(sql)).fetch_all(&mut *conn).await.map_err(err)?;
    // Views reading views that read the table go too, or the rename finds them reading
    // a missing view; they are kept in rowid order, which is an order they can be created in.
    let mut reached: HashSet<String> = HashSet::from([table.to_ascii_lowercase()]);
    loop {
        let more: Vec<String> = rows
            .iter()
            .filter(|r| r.0 == "view" && !reached.contains(&r.1.to_ascii_lowercase()) && names_any(&r.3, &reached))
            .map(|r| r.1.to_ascii_lowercase())
            .collect();
        if more.is_empty() {
            break;
        }
        reached.extend(more);
    }
    let mut out: Vec<Dependent> = rows
        .iter()
        .filter(|r| r.0 == "view" && reached.contains(&r.1.to_ascii_lowercase()))
        .map(|r| Dependent { kind: "View", name: r.1.clone(), on: String::new(), sql: r.3.clone(), on_dropped_view: false })
        .collect();
    for (kind, name, on, sql) in &rows {
        if kind != "trigger" || on.eq_ignore_ascii_case(table) {
            continue; // the table's own triggers are in the design
        }
        let on_dropped_view = reached.contains(&on.to_ascii_lowercase());
        if on_dropped_view || names_any(sql, &reached) {
            out.push(Dependent { kind: "Trigger", name: name.clone(), on: on.clone(), sql: sql.clone(), on_dropped_view });
        }
    }
    Ok(out)
}

/// The dependents that don't compile, as (name, kind, reason). SQLite checks neither a
/// view nor a trigger when it creates one: a view is prepared, and a trigger by preparing
/// a statement that fires it.
pub(super) async fn broken_dependents(conn: &mut SqliteConnection, schema: &str, dependents: &[&Dependent]) -> Result<Vec<(String, &'static str, String)>, String> {
    let mut broken = Vec::new();
    let mut checked_on: HashSet<String> = HashSet::new();
    for d in dependents {
        if d.kind == "View" {
            if let Some(e) = prepare_error(conn, &format!("SELECT * FROM {}", qualified(schema, &d.name))).await? {
                broken.push((d.name.clone(), "View", e));
            }
        } else if checked_on.insert(d.on.to_ascii_lowercase()) {
            // Every trigger on the object is checked; only dependents are reported.
            let failing = broken_triggers_on(conn, schema, &d.on).await?;
            for other in dependents.iter().filter(|o| o.kind == "Trigger" && o.on.eq_ignore_ascii_case(&d.on)) {
                if let Some(e) = failing.get(&other.name) {
                    broken.push((other.name.clone(), "Trigger", e.clone()));
                }
            }
        }
    }
    Ok(broken)
}

/// Names of the dependents that are already broken, which a save doesn't blame on itself.
pub(super) async fn broken_names(conn: &mut SqliteConnection, schema: &str, dependents: &[Dependent]) -> Result<HashSet<String>, String> {
    let all: Vec<&Dependent> = dependents.iter().collect();
    Ok(broken_dependents(conn, schema, &all).await?.into_iter().map(|(name, _, _)| name).collect())
}

/// A row `PRAGMA foreign_key_check` reports: (table, rowid, parent). The key's number is
/// left out, because SQLite renumbers a table's keys when one is added or removed, and a
/// violation that was there before would look new.
type Violation = (String, Option<i64>, String);

async fn violations(conn: &mut SqliteConnection, schema: &str) -> Result<HashSet<Violation>, String> {
    let sql = format!("PRAGMA {}.foreign_key_check", quote_ident(schema));
    let rows: Vec<(String, Option<i64>, String, i64)> = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| format!("The foreign keys can't be checked: {}\n\nNothing was changed.", err(e)))?;
    Ok(rows.into_iter().map(|(t, r, p, _)| (t, r, p)).collect())
}

/// AUTOINCREMENT's counter for the table, which dropping it deletes.
async fn sequence(conn: &mut SqliteConnection, schema: &str, table: &str) -> Result<Option<i64>, String> {
    let s = quote_ident(schema);
    let has: Option<i64> = sqlx::query_scalar(AssertSqlSafe(format!("SELECT 1 FROM {s}.sqlite_schema WHERE name = 'sqlite_sequence'")))
        .fetch_optional(&mut *conn)
        .await
        .map_err(err)?;
    if has.is_none() {
        return Ok(None);
    }
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT seq FROM {s}.sqlite_sequence WHERE name = ?1")))
        .bind(table)
        .fetch_optional(&mut *conn)
        .await
        .map_err(err)
}

/// Rebuilds the table in one transaction, with foreign key enforcement off around it and
/// restored after, and returns it as reloaded.
pub async fn rebuild(pool: &SqlitePool, original: &TableDesign, edited: &TableDesign) -> Result<TableDesign, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    // It can't change inside a transaction, so it is turned off before one starts.
    let enforced: bool = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&mut *conn).await.map_err(err)?;
    if enforced {
        sqlx::raw_sql("PRAGMA foreign_keys = OFF").execute(&mut *conn).await.map_err(err)?;
    }
    let result = match begin_immediate(&mut conn).await {
        Ok(()) => {
            let result = run(&mut conn, original, edited, enforced).await;
            end_write(&mut conn, result).await
        }
        Err(e) => Err(e),
    };
    if enforced && sqlx::raw_sql("PRAGMA foreign_keys = ON").execute(&mut *conn).await.is_err() {
        // A pooled connection must enforce what the profile says, or be closed.
        conn.close_on_drop();
    }
    result?;
    load_on(&mut conn, &edited.schema, &original.name).await
}

async fn run(conn: &mut PoolConnection<Sqlite>, original: &TableDesign, edited: &TableDesign, enforced: bool) -> Result<(), String> {
    let schema = &edited.schema;
    let table = &original.name;
    let temp = temp_name(table);
    let exec = async |conn: &mut PoolConnection<Sqlite>, statement: &str| -> Result<(), String> {
        sqlx::raw_sql(AssertSqlSafe(statement)).execute(&mut **conn).await.map(drop).map_err(|e| {
            // Errors name the new table by its temporary name.
            let message = err(e).replace(&temp, table);
            format!("{message}\n\nFailed statement:\n{statement}\n\nNothing was changed.")
        })
    };
    let taken: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!("SELECT name FROM {}.sqlite_schema WHERE name = ?1 COLLATE NOCASE", quote_ident(schema))))
        .bind(&temp)
        .fetch_optional(&mut **conn)
        .await
        .map_err(err)?;
    if let Some(taken) = taken {
        return Err(format!("The rebuild builds the new table as \"{temp}\", and \"{taken}\" already exists. Rename or drop it first."));
    }
    let before = if enforced { violations(conn, schema).await? } else { HashSet::new() };

    let first = steps(original, edited);
    for statement in &first.renames {
        exec(conn, statement).await?;
    }
    let design = if first.renames.is_empty() { edited.clone() } else { with_stored_text(original, edited, &load_on(conn, schema, table).await?) };
    let s = steps(original, &design);
    let dependents = dependents(conn, schema, table).await?;
    let broken_before = broken_names(conn, schema, &dependents).await?;
    let counter = sequence(conn, schema, table).await?;

    exec(conn, &s.create).await?;
    match &s.copy {
        Some(copy) => exec(conn, copy).await?,
        None => {
            let rows: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {}", qualified(schema, table))))
                .fetch_one(&mut **conn)
                .await
                .map_err(err)?;
            if rows > 0 {
                return Err("No field of the table is kept, so its rows can't be carried over. Nothing was changed.".into());
            }
        }
    }
    // A view or trigger naming the table must go before the rename, which checks the
    // whole schema: one that used a dropped field would fail it, unnamed.
    for d in dependents.iter().filter(|d| d.kind == "Trigger" && !d.on_dropped_view) {
        exec(conn, &format!("DROP TRIGGER {}", qualified(schema, &d.name))).await?;
    }
    for d in dependents.iter().filter(|d| d.kind == "View") {
        exec(conn, &format!("DROP VIEW {}", qualified(schema, &d.name))).await?;
    }
    exec(conn, &s.drop).await?;
    exec(conn, &s.rename).await?;
    for statement in &s.objects {
        exec(conn, statement).await?;
    }
    // All are created before any is checked, since one view can read another.
    let mut broken = Vec::new();
    let mut created = Vec::new();
    for d in &dependents {
        match sqlx::raw_sql(AssertSqlSafe(qualify_trigger(&d.sql, schema))).execute(&mut **conn).await {
            Ok(_) => created.push(d),
            Err(e) => broken.push(format!("{} \"{}\" wouldn't work after the change: {}", d.kind, d.name, err(e))),
        }
    }
    for (name, kind, e) in broken_dependents(conn, schema, &created).await? {
        if !broken_before.contains(&name) {
            broken.push(format!("{kind} \"{name}\" wouldn't work after the change: {e}"));
        }
    }
    let triggers: Vec<String> = design.triggers.iter().map(|t| t.name.clone()).collect();
    let named = TableDesign { name: table.clone(), ..design.clone() };
    broken.extend(broken_triggers(conn, &named, &triggers).await?);
    if !broken.is_empty() {
        return Err(format!("{}\n\nNothing was changed.", broken.join("\n")));
    }

    if let Some(counter) = counter.filter(|_| design.columns.iter().any(|c| c.autoincrement)) {
        let s = quote_ident(schema);
        let updated = sqlx::query(AssertSqlSafe(format!("UPDATE {s}.sqlite_sequence SET seq = max(seq, ?1) WHERE name = ?2")))
            .bind(counter)
            .bind(table)
            .execute(&mut **conn)
            .await
            .map_err(err)?;
        if updated.rows_affected() == 0 {
            sqlx::query(AssertSqlSafe(format!("INSERT INTO {s}.sqlite_sequence (name, seq) VALUES (?1, ?2)")))
                .bind(table)
                .bind(counter)
                .execute(&mut **conn)
                .await
                .map_err(err)?;
        }
    }
    if enforced {
        let after = violations(conn, schema).await?;
        let mut new: Vec<&Violation> = after.difference(&before).collect();
        if !new.is_empty() {
            new.sort();
            let shown: Vec<String> = new
                .iter()
                .take(10)
                .map(|(t, rowid, parent)| match rowid {
                    Some(r) => format!("  row {r} of \"{t}\" has no match in \"{parent}\""),
                    None => format!("  a row of \"{t}\" has no match in \"{parent}\""),
                })
                .collect();
            let more = if new.len() > 10 { format!("\n  and {} more", new.len() - 10) } else { String::new() };
            return Err(format!("The change breaks foreign keys:\n{}{more}\n\nNothing was changed.", shown.join("\n")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::model::{ColumnDesign, ForeignKeyDesign, TriggerTiming};
    use super::super::sqlite::{generate_table_ddl, load_table_design, save_table_design};
    use super::*;
    use crate::connections::model::{AttachedDatabase, sample_sqlite};
    use crate::connections::sqlite::{pool as open_pool, tests::make_db};

    async fn fixture(sql: &str) -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), sql).await;
        make_db(&dir.path().join("other.db"), "CREATE TABLE ot (a INTEGER PRIMARY KEY, b TEXT); INSERT INTO ot VALUES (1, 'x')").await;
        let mut config = sample_sqlite("s", &dir.path().join("main.db").to_string_lossy());
        config.attached = vec![AttachedDatabase { alias: "other".into(), path: dir.path().join("other.db").to_string_lossy().into() }];
        (dir, open_pool(&config))
    }

    const ITEMS: &str = "CREATE TABLE item (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, price REAL CHECK (price >= 0), note);
         CREATE INDEX ix_name ON item (lower(name));
         CREATE TABLE log (msg);
         CREATE TRIGGER item_log AFTER INSERT ON item BEGIN INSERT INTO log VALUES (new.name); END;
         CREATE TABLE line (item_id INTEGER REFERENCES item (id), qty);
         CREATE VIEW priced AS SELECT name AS name, price FROM item;
         CREATE TRIGGER priced_ins INSTEAD OF INSERT ON priced BEGIN INSERT INTO item (name, price) VALUES (new.name, new.price); END;
         CREATE TRIGGER line_check BEFORE INSERT ON line BEGIN SELECT RAISE(ABORT, 'no item') WHERE (SELECT count(*) FROM item WHERE id = new.item_id) = 0; END;
         CREATE VIEW cheap AS SELECT name FROM priced WHERE price < 2;
         CREATE TRIGGER line_note AFTER UPDATE OF qty ON line BEGIN UPDATE item SET note = 'changed' WHERE id = new.item_id; END;
         INSERT INTO item (name, price, note) VALUES ('a', 1.5, 'n1'), ('b', 2, NULL), ('c', 3, 'gone');
         DELETE FROM item WHERE name = 'c';
         INSERT INTO line VALUES (1, 10), (2, 20);";

    async fn rows(pool: &SqlitePool, sql: &str) -> Vec<String> {
        sqlx::query_scalar(AssertSqlSafe(sql)).fetch_all(pool).await.unwrap()
    }

    async fn edit(pool: &SqlitePool, table: &str, change: impl Fn(&mut TableDesign)) -> Result<TableDesign, String> {
        let original = load_table_design(pool, "main", table).await.unwrap().normalized_sqlite();
        let mut edited = original.clone();
        change(&mut edited);
        save_table_design(pool, Some(&original), &edited.normalized_sqlite()).await
    }

    #[tokio::test]
    async fn a_type_change_keeps_rows_objects_views_and_other_triggers() {
        let (_dir, pool) = fixture(ITEMS).await;
        let saved = edit(&pool, "item", |d| {
            d.columns[2].data_type = "NUMERIC".into(); // price
            d.columns[1].not_null = true; // name
            d.columns.swap(2, 3); // note before price
        })
        .await
        .unwrap();
        assert_eq!(saved.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name", "note", "price"]);
        assert_eq!((saved.columns[3].data_type.as_str(), saved.columns[1].not_null), ("NUMERIC", true));
        assert_eq!(rows(&pool, "SELECT id || ':' || name || ':' || price || ':' || ifnull(note, '-') FROM item ORDER BY id").await, ["1:a:1.5:n1", "2:b:2:-"]);
        assert_eq!(saved.indexes.len(), 1);
        assert_eq!(saved.checks[0].expression, "price >= 0");
        // The view, its trigger and another table's trigger are back and work.
        sqlx::raw_sql("INSERT INTO priced VALUES ('d', 4); INSERT INTO line VALUES (4, 1)").execute(&pool).await.unwrap();
        assert!(sqlx::raw_sql("INSERT INTO line VALUES (99, 1)").execute(&pool).await.unwrap_err().to_string().contains("no item"));
        // The fixture's rows logged themselves; the copy logs nothing, and the new row does.
        assert_eq!(rows(&pool, "SELECT msg FROM log").await, ["a", "b", "c", "d"], "the table's own trigger runs");
        // AUTOINCREMENT goes on from 3 (a deleted row's id), not from the last row's 2.
        assert_eq!(rows(&pool, "SELECT id || '' FROM item WHERE name = 'd'").await, ["4"]);
        assert_eq!(rows(&pool, "SELECT name FROM cheap").await, ["a"], "a view over a dependent view is back");
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&pool).await.unwrap();
        assert_eq!(fk, 1, "enforcement is back on the pool's connections");
    }

    #[tokio::test]
    async fn a_rename_with_a_rebuild_rewrites_what_names_the_field() {
        let (_dir, pool) = fixture(ITEMS).await;
        let saved = edit(&pool, "item", |d| {
            d.columns[1].name = "title".into();
            d.columns[1].data_type = "VARCHAR".into();
            d.columns[1].length = Some(40);
        })
        .await
        .unwrap();
        assert_eq!(saved.columns[1].name, "title");
        assert_eq!(saved.indexes[0].columns[0].column, "lower(\"title\")");
        assert!(saved.triggers[0].body.as_deref().unwrap().contains("new.\"title\""), "{:?}", saved.triggers[0].body);
        assert_eq!(rows(&pool, "SELECT name FROM priced ORDER BY 1").await, ["a", "b"]);
    }

    #[tokio::test]
    async fn the_preview_shows_the_sequence() {
        let (_dir, pool) = fixture(ITEMS).await;
        let original = load_table_design(&pool, "main", "item").await.unwrap().normalized_sqlite();
        let mut edited = original.clone();
        edited.columns[3].data_type = "TEXT".into();
        edited.columns.remove(2);
        edited.checks.clear();
        let plan = generate_table_ddl(Some(&original), &edited.normalized_sqlite()).unwrap();
        let text = plan.statements.join(";\n");
        assert!(plan.statements[0].starts_with("-- Rebuilds the table"), "{text}");
        assert!(text.contains("CREATE TABLE \"main\".\"huxdb_new_item\""), "{text}");
        assert!(text.contains("INSERT INTO \"main\".\"huxdb_new_item\" (\"id\", \"name\", \"note\") SELECT \"id\", \"name\", \"note\" FROM \"main\".\"item\""), "{text}");
        assert!(text.contains("DROP TABLE \"main\".\"item\";\nALTER TABLE \"main\".\"huxdb_new_item\" RENAME TO \"item\""), "{text}");
        assert!(text.contains("AUTOINCREMENT's counter"), "{text}");
    }

    #[tokio::test]
    async fn a_view_using_a_dropped_field_fails_the_save() {
        let (_dir, pool) = fixture(ITEMS).await;
        let before = rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await;
        let e = edit(&pool, "item", |d| {
            d.columns.remove(2); // price, which the view and the check use
            d.checks.clear();
        })
        .await
        .unwrap_err();
        assert!(e.contains("View \"priced\" wouldn't work after the change: no such column: price"), "{e}");
        assert_eq!(rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await, before);
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&pool).await.unwrap();
        assert_eq!(fk, 1);
    }

    #[tokio::test]
    async fn without_dropping_dependents_the_rename_fails() {
        // Why views naming the table are dropped first: with the SQLite huxdb bundles,
        // renaming the new table into place rechecks the schema, and a view naming the
        // dropped table fails it. (A newer sqlite3 shell, 3.54, lets it pass.)
        let (_dir, pool) = fixture("CREATE TABLE t (a, b); CREATE VIEW v AS SELECT b FROM t;").await;
        let e = sqlx::raw_sql("PRAGMA foreign_keys = OFF; BEGIN; CREATE TABLE n (a); INSERT INTO n SELECT a FROM t; DROP TABLE t; ALTER TABLE n RENAME TO t;")
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(err(e).contains("error in view v"));
    }

    #[tokio::test]
    async fn another_tables_trigger_using_a_dropped_field_fails_the_save() {
        let (_dir, pool) = fixture(ITEMS).await;
        let before = rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await;
        let e = edit(&pool, "item", |d| {
            d.columns.remove(3); // note, which only line_note uses
        })
        .await
        .unwrap_err();
        assert!(e.contains("Trigger \"line_note\" wouldn't work after the change: no such column: note"), "{e}");
        assert_eq!(rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await, before);
        // The same through a rebuild.
        let e = edit(&pool, "item", |d| {
            d.columns.remove(3);
            d.columns[1].not_null = true;
        })
        .await
        .unwrap_err();
        assert!(e.contains("Trigger \"line_note\" wouldn't work after the change: no such column: note"), "{e}");
        assert_eq!(rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await, before);
    }

    #[tokio::test]
    async fn what_the_designer_doesnt_hold_blocks_a_rebuild_only() {
        let (_dir, pool) = fixture("CREATE TABLE t (a TEXT UNIQUE ON CONFLICT REPLACE, b)").await;
        let original = load_table_design(&pool, "main", "t").await.unwrap().normalized_sqlite();
        assert!(!original.unmodeled.is_empty());
        let mut edited = original.clone();
        edited.columns[1].data_type = "INTEGER".into();
        let e = generate_table_ddl(Some(&original), &edited.normalized_sqlite()).unwrap_err();
        assert!(e.contains("would lose") && e.contains("ON CONFLICT"), "{e}");
        assert!(save_table_design(&pool, Some(&original), &edited.normalized_sqlite()).await.is_err());
        // A change ALTER TABLE makes still saves.
        let mut edited = original.clone();
        edited.columns.push(ColumnDesign { name: "c".into(), ..Default::default() });
        save_table_design(&pool, Some(&original), &edited.normalized_sqlite()).await.unwrap();
    }

    #[tokio::test]
    async fn a_without_rowid_table_keeping_no_field_needs_to_be_empty() {
        let (_dir, pool) = fixture("CREATE TABLE w (k TEXT PRIMARY KEY, v) WITHOUT ROWID; CREATE TABLE e (k TEXT PRIMARY KEY, v) WITHOUT ROWID; INSERT INTO w VALUES ('a', 1);").await;
        let replace = |d: &mut TableDesign| d.columns = vec![ColumnDesign { name: "n".into(), data_type: "TEXT".into(), key_order: Some(1), ..Default::default() }];
        let e = edit(&pool, "w", replace).await.unwrap_err();
        assert!(e.contains("No field of the table is kept"), "{e}");
        assert_eq!(rows(&pool, "SELECT k FROM w").await, ["a"]);
        let saved = edit(&pool, "e", replace).await.unwrap();
        assert_eq!(saved.columns.len(), 1);
    }

    #[tokio::test]
    async fn a_field_named_rowid_takes_the_rowid_out_of_the_copy() {
        let (_dir, pool) = fixture("CREATE TABLE r (rowid TEXT, v); INSERT INTO r VALUES ('x', 1), ('y', 2);").await;
        edit(&pool, "r", |d| d.columns[1].data_type = "INTEGER".into()).await.unwrap();
        assert_eq!(rows(&pool, "SELECT \"rowid\" || v FROM r ORDER BY v").await, ["x1", "y2"]);
    }

    #[tokio::test]
    async fn a_table_by_the_temporary_name_is_left_alone() {
        let (_dir, pool) = fixture("CREATE TABLE t (a); CREATE TABLE huxdb_new_t (z); INSERT INTO huxdb_new_t VALUES (1);").await;
        let e = edit(&pool, "t", |d| d.columns[0].data_type = "TEXT".into()).await.unwrap_err();
        assert!(e.contains("\"huxdb_new_t\" already exists"), "{e}");
        assert_eq!(rows(&pool, "SELECT z || '' FROM huxdb_new_t").await, ["1"]);
    }

    #[tokio::test]
    async fn data_that_breaks_the_new_design_fails_with_the_reason() {
        let (_dir, pool) = fixture(ITEMS).await;
        let e = edit(&pool, "item", |d| d.columns[3].not_null = true).await.unwrap_err(); // note has a NULL
        assert!(e.contains("NOT NULL constraint failed: item.note") && e.contains("Nothing was changed"), "{e}");
        let e = edit(&pool, "item", |d| {
            d.options.strict = true;
            d.columns[3].data_type = "INTEGER".into();
        })
        .await
        .unwrap_err();
        assert!(e.contains("cannot store TEXT value in INTEGER column item.note"), "{e}");
        assert_eq!(rows(&pool, "SELECT name FROM item ORDER BY 1").await, ["a", "b"]);
    }

    #[tokio::test]
    async fn a_new_foreign_key_violated_by_existing_rows_fails() {
        let (_dir, pool) = fixture(ITEMS).await;
        let before = rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await;
        let e = edit(&pool, "line", |d| {
            d.columns[1].data_type = "INTEGER".into();
            d.foreign_keys.push(ForeignKeyDesign { columns: vec!["qty".into()], ref_schema: "main".into(), ref_table: "item".into(), ..Default::default() });
        })
        .await
        .unwrap_err();
        assert!(e.contains("row 1 of \"line\" has no match in \"item\"") && e.contains("row 2 of"), "{e}");
        assert_eq!(rows(&pool, "SELECT sql FROM sqlite_schema ORDER BY name").await, before);
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&pool).await.unwrap();
        assert_eq!(fk, 1);
    }

    #[tokio::test]
    async fn a_table_others_reference_keeps_its_children_and_rowids() {
        let (_dir, pool) = fixture("CREATE TABLE p (name TEXT UNIQUE, n); CREATE TABLE c (pname REFERENCES p (name)); INSERT INTO p VALUES ('a', 1), ('b', 2); DELETE FROM p WHERE name = 'a'; INSERT INTO p VALUES ('z', 3); INSERT INTO c VALUES ('b');")
            .await;
        let saved = edit(&pool, "p", |d| {
            d.columns[1].data_type = "INTEGER".into();
        })
        .await
        .unwrap();
        assert_eq!(saved.uniques.len(), 1);
        assert_eq!(rows(&pool, "SELECT rowid || name FROM p ORDER BY rowid").await, ["2b", "3z"], "rowids carry over");
        assert_eq!(rows(&pool, "SELECT sql FROM sqlite_schema WHERE name = 'c'").await, ["CREATE TABLE c (pname REFERENCES p (name))"]);
        assert!(sqlx::raw_sql("DELETE FROM p WHERE name = 'b'").execute(&pool).await.is_err(), "the child's key still holds");
    }

    #[tokio::test]
    async fn options_and_order_change_in_an_attached_database() {
        let (_dir, pool) = fixture("SELECT 1").await;
        let original = load_table_design(&pool, "other", "ot").await.unwrap().normalized_sqlite();
        let mut edited = original.clone();
        edited.options.strict = true;
        edited.columns.swap(0, 1);
        edited.columns.push(ColumnDesign { name: "k".into(), data_type: "TEXT".into(), not_null: true, default: Some("(lower('K'))".into()), ..Default::default() });
        edited.triggers.push(super::super::model::TriggerDesign {
            name: "ot_t".into(),
            timing: TriggerTiming::After,
            for_each_row: true,
            on_delete: true,
            body: Some("SELECT 1;".into()),
            ..Default::default()
        });
        let saved = save_table_design(&pool, Some(&original), &edited.normalized_sqlite()).await.unwrap();
        assert!(saved.options.strict);
        assert_eq!(saved.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["b", "a", "k"]);
        assert_eq!(rows(&pool, "SELECT b || a || k FROM other.ot").await, ["x1k"]);
        assert_eq!(rows(&pool, "SELECT name FROM other.sqlite_schema WHERE type = 'trigger'").await, ["ot_t"]);
        assert_eq!(rows(&pool, "SELECT name FROM main.sqlite_schema").await, Vec::<String>::new());
    }
}
