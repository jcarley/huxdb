//! SQLite's side of the view designer. A view's design is its `CREATE VIEW` text from
//! `sqlite_schema`, split into the column list and the query. SQLite has no `CREATE OR
//! REPLACE VIEW`, so a change is DROP + CREATE in one transaction, which also drops the
//! view's triggers: their text is read first and run again. SQLite checks neither the new
//! query nor the views that read this one, so Save does both.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use libsqlite3_sys as ffi;
use sqlx::pool::PoolConnection;
use sqlx::{AssertSqlSafe, Column, Row, Sqlite, SqliteConnection, SqlitePool};

use super::view::{PREVIEW_ROWS, QueryResult, ViewDesign};
use crate::editor::session_sqlite::check_single_read;
use crate::query::session_sqlite::{columns_of, row_text};
use crate::sql::{qualified, query_text, quote_ident};
use crate::sql_sqlite::{Token, lex, lex_spans};

/// How long Preview and Explain may run.
const READ_TIMEOUT: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(30) };

pub(crate) fn err(e: sqlx::Error) -> String {
    match e.as_database_error() {
        Some(db) => db.message().to_string(),
        None => e.to_string(),
    }
}

/// The column list (the text between its parentheses) and the query of a `CREATE VIEW`
/// text: `CREATE [TEMP] VIEW [IF NOT EXISTS] [schema.]name [(columns)] AS query`.
/// Comments in the head are dropped; the query is kept as written.
pub(crate) fn split_view_sql(sql: &str) -> Option<(Option<String>, String)> {
    let spans = lex_spans(sql);
    let mut j = spans.iter().position(|(t, _)| t.is("VIEW"))? + 1;
    if spans.get(j)?.0.is("IF") {
        j += 3; // IF NOT EXISTS
    }
    spans.get(j)?.0.name()?;
    j += 1;
    if spans.get(j).is_some_and(|(t, _)| t.is_punct('.')) {
        j += 2;
    }
    let mut columns = None;
    if spans.get(j)?.0.is_punct('(') {
        let mut depth = 0;
        let close = (j..spans.len()).find(|&k| {
            match &spans[k].0 {
                t if t.is_punct('(') => depth += 1,
                t if t.is_punct(')') => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        columns = Some(sql[spans[j].1.end..spans[close].1.start].trim().to_string()).filter(|c| !c.is_empty());
        j = close + 1;
    }
    let (as_token, range) = spans.get(j)?;
    if !as_token.is("AS") {
        return None;
    }
    Some((columns, sql[range.end..].trim().to_string()))
}

/// A column list may hold only names, each quote closed, and the commas between them.
fn valid_column_list(text: &str) -> bool {
    let tokens = lex_spans(text);
    let closed = |range: &std::ops::Range<usize>| {
        let quoted = &text[range.clone()];
        let close = match quoted.chars().next() {
            Some('[') => ']',
            Some(c) => c,
            None => return false,
        };
        quoted.chars().count() >= 2 && quoted.ends_with(close)
    };
    !tokens.is_empty()
        && tokens.len() % 2 == 1
        && tokens.iter().enumerate().all(|(i, (t, range))| match t {
            Token::Word(_) => i % 2 == 0,
            Token::Name(_) => i % 2 == 0 && closed(range),
            _ => i % 2 == 1 && t.is_punct(','),
        })
}

/// The column list as Save writes it: rebuilt from its names, each quoted where SQLite
/// needs it, so the text as typed never reaches the statement.
fn column_list_sql(text: &str) -> String {
    lex(text)
        .iter()
        .filter_map(Token::name)
        .map(|name| crate::explorer::sqlite::quoted(name).unwrap_or_else(|| name.to_string()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A trigger's or view's text with its name qualified by `schema`: run unqualified,
/// `CREATE TRIGGER … ON v` looks for `v` in `main`, and SQLite stores the text without the
/// schema.
pub(crate) fn qualify_trigger(sql: &str, schema: &str) -> String {
    let spans = lex_spans(sql);
    let Some(mut j) = spans.iter().position(|(t, _)| t.is("TRIGGER") || t.is("VIEW")).map(|i| i + 1) else { return sql.to_string() };
    if spans.get(j).is_some_and(|(t, _)| t.is("IF")) {
        j += 3;
    }
    let qualified_already = spans.get(j + 1).is_some_and(|(t, _)| t.is_punct('.'));
    match spans.get(j) {
        Some((_, range)) if !qualified_already => format!("{}{}.{}", &sql[..range.start], quote_ident(schema), &sql[range.start..]),
        _ => sql.to_string(),
    }
}

/// What Save runs. An existing view keeps its name (the designer doesn't rename views); a
/// change drops it, creates it and runs its triggers again; no change runs nothing.
pub fn generate_view_ddl(original: Option<&ViewDesign>, edited: &ViewDesign, triggers: &[String]) -> Vec<String> {
    if let Some(o) = original
        && o.definition == edited.definition
        && o.column_names == edited.column_names
    {
        return Vec::new();
    }
    let name = qualified(&edited.schema, original.map_or(&edited.name, |o| &o.name));
    let mut out = Vec::new();
    if original.is_some() {
        out.push(format!("DROP VIEW {name}"));
    }
    let columns = edited.column_names.as_deref().map(|c| format!(" ({})", column_list_sql(c))).unwrap_or_default();
    // The query on its own line, so a trailing `-- comment` ends there and reloads as typed.
    out.push(format!("CREATE VIEW {name}{columns} AS\n{}", edited.definition));
    if original.is_some() {
        out.extend(triggers.iter().map(|t| qualify_trigger(t, &edited.schema)));
    }
    out
}

/// The view's row in `schema`'s `sqlite_schema`, found ignoring case: (name, sql).
async fn view_row(conn: &mut SqliteConnection, schema: &str, view: &str) -> Result<Option<(String, String)>, String> {
    let sql = format!("SELECT name, sql FROM {}.sqlite_schema WHERE type = 'view' AND name = ?1 COLLATE NOCASE", quote_ident(schema));
    sqlx::query_as(AssertSqlSafe(sql)).bind(view).fetch_optional(&mut *conn).await.map_err(err)
}

async fn triggers_of(conn: &mut SqliteConnection, schema: &str, view: &str) -> Result<Vec<String>, String> {
    let sql = format!(
        "SELECT sql FROM {}.sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE AND sql IS NOT NULL ORDER BY rowid",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql)).bind(view).fetch_all(&mut *conn).await.map_err(err)
}

async fn load_on(conn: &mut SqliteConnection, schema: &str, view: &str) -> Result<ViewDesign, String> {
    let (name, sql) = view_row(conn, schema, view).await?.ok_or_else(|| format!("View {schema}.{view} doesn't exist."))?;
    let (column_names, definition) = split_view_sql(&sql).ok_or_else(|| format!("The definition of {name} couldn't be read."))?;
    let triggers = triggers_of(conn, schema, &name).await?;
    let definition = definition.trim_end_matches(';').trim_end().to_string();
    Ok(ViewDesign { schema: schema.to_string(), name, definition, column_names, triggers, ..Default::default() })
}

pub async fn load_view_design(pool: &SqlitePool, schema: &str, view: &str) -> Result<ViewDesign, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    load_on(&mut conn, schema, view).await
}

/// Why `sql` doesn't prepare, or None if it does. Through the raw handle, so nothing is
/// cached or run.
pub(crate) async fn prepare_error(conn: &mut SqliteConnection, sql: &str) -> Result<Option<String>, String> {
    let mut handle = conn.lock_handle().await.map_err(err)?;
    let db = handle.as_raw_handle().as_ptr();
    // SAFETY: the handle is locked, so the connection is open and idle; `sql` outlives the
    // call and its length is given; the statement is finalized here.
    unsafe {
        let mut stmt = null_mut();
        let mut tail: *const c_char = null();
        let rc = ffi::sqlite3_prepare_v2(db, sql.as_ptr().cast(), sql.len() as c_int, &mut stmt, &mut tail);
        ffi::sqlite3_finalize(stmt);
        Ok((rc != ffi::SQLITE_OK).then(|| CStr::from_ptr(ffi::sqlite3_errmsg(db)).to_string_lossy().into_owned()))
    }
}

/// `BEGIN IMMEDIATE`, saying who to look for when the file is locked.
pub(crate) async fn begin_immediate(conn: &mut SqliteConnection) -> Result<(), String> {
    sqlx::raw_sql("BEGIN IMMEDIATE").execute(&mut *conn).await.map(drop).map_err(|e| {
        let message = err(e);
        if message.contains("locked") {
            format!("{message}. Another tab or program holds a write transaction on this file, and it didn't end within 5 seconds.")
        } else {
            message
        }
    })
}

/// Commits after `result` succeeded, otherwise rolls back, and passes `result` on. A
/// connection that may still be in the transaction is closed, never returned to the pool.
pub(crate) async fn end_write<T>(conn: &mut PoolConnection<Sqlite>, result: Result<T, String>) -> Result<T, String> {
    let ended = match &result {
        Ok(_) => sqlx::raw_sql("COMMIT").execute(&mut **conn).await.map_err(err),
        Err(_) => sqlx::raw_sql("ROLLBACK").execute(&mut **conn).await.map_err(err),
    };
    if let Err(e) = ended {
        conn.close_on_drop();
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut **conn).await;
        return Err(result.err().unwrap_or(e));
    }
    result
}

/// Every view of `schema` but `except` that doesn't prepare now, with the reason.
async fn broken_views(conn: &mut SqliteConnection, schema: &str, except: &str) -> Result<HashMap<String, String>, String> {
    let sql = format!("SELECT name FROM {}.sqlite_schema WHERE type = 'view' AND name <> ?1 COLLATE NOCASE ORDER BY name", quote_ident(schema));
    let views: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql)).bind(except).fetch_all(&mut *conn).await.map_err(err)?;
    let mut broken = HashMap::new();
    for view in views {
        if let Some(error) = prepare_error(conn, &format!("SELECT * FROM {}", qualified(schema, &view))).await? {
            broken.insert(view, error);
        }
    }
    Ok(broken)
}

/// The view's triggers that don't compile now, with the reason. SQLite checks a trigger only
/// when a statement that fires it is prepared, so one is prepared for each trigger's event,
/// changing nothing (`WHERE 0`) and never run.
pub(crate) async fn broken_triggers(conn: &mut SqliteConnection, schema: &str, view: &str) -> Result<HashMap<String, String>, String> {
    let sql = format!("SELECT name, sql FROM {}.sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE AND sql IS NOT NULL", quote_ident(schema));
    let triggers: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(sql)).bind(view).fetch_all(&mut *conn).await.map_err(err)?;
    let target = qualified(schema, view);
    let mut broken = HashMap::new();
    for (name, text) in triggers {
        let (_, event) = crate::explorer::sqlite::trigger_timing_event(&text);
        let probe = if event.starts_with("INSERT") {
            format!("INSERT INTO {target} SELECT * FROM {target} WHERE 0")
        } else if event.starts_with("DELETE") {
            format!("DELETE FROM {target} WHERE 0")
        } else {
            // `UPDATE OF a, b` fires only for a change to one of its columns.
            let listed = event.strip_prefix("UPDATE OF ").and_then(|columns| columns.split(", ").next()).map(str::to_string);
            let first = match listed {
                Some(column) => Some(column),
                None => columns_of(conn, &format!("SELECT * FROM {target}")).await.into_iter().next(),
            };
            let Some(column) = first else { continue };
            let column = quote_ident(&column);
            format!("UPDATE {target} SET {column} = {column} WHERE 0")
        };
        if let Some(error) = prepare_error(conn, &probe).await? {
            broken.insert(name, error);
        }
    }
    Ok(broken)
}

/// Creates the view, or drops and re-creates it with its triggers, in one transaction, and
/// returns it as reloaded, with a warning for each other view of its database that worked
/// before and doesn't now. The save is undone if the new query doesn't work.
pub async fn save_view_design(pool: &SqlitePool, original: Option<&ViewDesign>, edited: &ViewDesign) -> Result<ViewDesign, String> {
    if let Some(columns) = &edited.column_names
        && !valid_column_list(columns)
    {
        return Err("The column list must be column names separated by commas.".into());
    }
    let name = original.map_or(&edited.name, |o| &o.name).clone();
    let mut conn = pool.acquire().await.map_err(err)?;
    // One statement that reads, or anything after it would run inside the save.
    check_single_read(&mut conn, query_text(&edited.definition))
        .await
        .map_err(|e| format!("The definition must be a single query that changes nothing. {e}"))?;
    begin_immediate(&mut conn).await?;
    let result = save_in_transaction(&mut conn, original, edited, &name).await;
    let warnings = end_write(&mut conn, result).await?;
    let mut saved = load_on(&mut conn, &edited.schema, &name).await?;
    saved.warnings = warnings;
    Ok(saved)
}

async fn save_in_transaction(conn: &mut PoolConnection<Sqlite>, original: Option<&ViewDesign>, edited: &ViewDesign, name: &str) -> Result<Vec<String>, String> {
    let schema = &edited.schema;
    let triggers = if original.is_some() { triggers_of(conn, schema, name).await? } else { Vec::new() };
    let statements = generate_view_ddl(original, edited, &triggers);
    if statements.is_empty() {
        return Ok(Vec::new());
    }
    let before = broken_views(conn, schema, name).await?;
    let triggers_before = broken_triggers(conn, schema, name).await?;
    for statement in &statements {
        if let Err(e) = sqlx::raw_sql(AssertSqlSafe(statement.as_str())).execute(&mut **conn).await {
            return Err(format!("{}\n\nFailed statement:\n{statement}", err(e)));
        }
    }
    // SQLite creates a view without checking its query; a broken one isn't saved.
    if let Some(e) = prepare_error(conn, &format!("SELECT * FROM {}", qualified(schema, name))).await? {
        return Err(format!("The view's query doesn't work: {e}"));
    }
    let after = broken_views(conn, schema, name).await?;
    let mut warnings: Vec<String> =
        after.into_iter().filter(|(view, _)| !before.contains_key(view)).map(|(view, e)| format!("View {view} no longer works: {e}")).collect();
    warnings.sort();
    let mut triggers: Vec<String> = broken_triggers(conn, schema, name)
        .await?
        .into_iter()
        .filter(|(trigger, _)| !triggers_before.contains_key(trigger))
        .map(|(trigger, e)| format!("Trigger {trigger} no longer works: {e}"))
        .collect();
    triggers.sort();
    warnings.extend(triggers);
    Ok(warnings)
}

/// Starts a read: a transaction that only reads, stopped after `READ_TIMEOUT`.
async fn begin_read(conn: &mut PoolConnection<Sqlite>) -> Result<Instant, String> {
    sqlx::raw_sql("BEGIN").execute(&mut **conn).await.map_err(err)?;
    sqlx::raw_sql("PRAGMA query_only = ON").execute(&mut **conn).await.map_err(err)?;
    let deadline = Instant::now() + READ_TIMEOUT;
    conn.lock_handle().await.map_err(err)?.set_progress_handler(1000, move || Instant::now() < deadline);
    Ok(deadline)
}

/// Undoes `begin_read`. If any of it fails, the connection is closed rather than returned
/// to the pool read-only, mid-transaction or with a deadline set.
async fn end_read(conn: &mut PoolConnection<Sqlite>) {
    let removed = conn.lock_handle().await.map(|mut handle| handle.remove_progress_handler()).is_ok();
    let _ = sqlx::raw_sql("ROLLBACK").execute(&mut **conn).await;
    let reset = sqlx::raw_sql("PRAGMA query_only = OFF").execute(&mut **conn).await.is_ok();
    let idle = conn.lock_handle().await.map(|mut h| unsafe { ffi::sqlite3_get_autocommit(h.as_raw_handle().as_ptr()) } != 0).unwrap_or(false);
    if !(removed && reset && idle) {
        conn.close_on_drop();
    }
}

fn read_error(e: sqlx::Error, deadline: Instant) -> String {
    if Instant::now() >= deadline {
        format!("Stopped after {} seconds.", READ_TIMEOUT.as_secs())
    } else {
        err(e)
    }
}

/// The unsaved query's first rows, read in a transaction that only reads and is always
/// rolled back. Names in the query are looked up as a query tab would (main first), not
/// in the view's own database, because the view isn't created to run it.
pub async fn preview_rows(pool: &SqlitePool, definition: &str) -> Result<QueryResult, String> {
    let sql = format!("SELECT * FROM ({}\n) LIMIT {}", query_text(definition), PREVIEW_ROWS + 1);
    let mut conn = pool.acquire().await.map_err(err)?;
    check_single_read(&mut conn, &sql).await?;
    let deadline = begin_read(&mut conn).await;
    let fetched = match deadline {
        Ok(deadline) => sqlx::query(AssertSqlSafe(sql.as_str())).persistent(false).fetch_all(&mut *conn).await.map_err(|e| read_error(e, deadline)),
        Err(e) => Err(e),
    };
    end_read(&mut conn).await;
    let fetched = fetched?;
    let columns = match fetched.first() {
        Some(row) => row.columns().iter().map(|c| c.name().to_string()).collect(),
        None => columns_of(&mut conn, &sql).await,
    };
    let truncated = fetched.len() > PREVIEW_ROWS;
    let rows = fetched.iter().take(PREVIEW_ROWS).map(row_text).collect();
    Ok(QueryResult { columns, rows, truncated })
}

/// `EXPLAIN QUERY PLAN` of the unsaved query, as an indented tree: each row's `parent` is
/// another row's `id`.
pub async fn explain(pool: &SqlitePool, definition: &str) -> Result<Vec<String>, String> {
    let query = query_text(definition);
    let mut conn = pool.acquire().await.map_err(err)?;
    check_single_read(&mut conn, query).await?;
    let sql = format!("EXPLAIN QUERY PLAN {query}");
    let deadline = begin_read(&mut conn).await;
    let rows = match deadline {
        Ok(deadline) => sqlx::query_as::<_, (i64, i64, i64, String)>(AssertSqlSafe(sql.as_str()))
            .persistent(false)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| read_error(e, deadline)),
        Err(e) => Err(e),
    };
    end_read(&mut conn).await;
    Ok(plan_tree(rows?.into_iter().map(|(id, parent, _, detail)| (id, parent, detail))))
}

fn plan_tree(rows: impl Iterator<Item = (i64, i64, String)>) -> Vec<String> {
    let mut depth: HashMap<i64, usize> = HashMap::new();
    rows.map(|(id, parent, detail)| {
        let level = depth.get(&parent).map_or(0, |d| d + 1);
        depth.insert(id, level);
        format!("{}{detail}", "  ".repeat(level))
    })
    .collect()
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
            "CREATE TABLE t (a, b); INSERT INTO t VALUES (1, 'x'), (2, 'y');
             CREATE VIEW v /* head */ (x, y) -- why
             AS SELECT a, b FROM t;
             CREATE TRIGGER v_ins INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES (new.x, new.y); END;
             CREATE TRIGGER v_del INSTEAD OF DELETE ON v BEGIN DELETE FROM t WHERE a = old.x AND b = old.y; END;
             CREATE TRIGGER v_upd INSTEAD OF UPDATE OF y ON v BEGIN UPDATE t SET b = new.y WHERE a = old.x; END;
             CREATE VIEW reads_v AS SELECT x, y FROM v;
             CREATE TABLE gone (g); CREATE VIEW was_broken AS SELECT g FROM gone;
             PRAGMA legacy_alter_table = ON; DROP TABLE gone; PRAGMA legacy_alter_table = OFF;",
        )
        .await;
        make_db(
            &dir.path().join("other.db"),
            "CREATE TABLE ot (n); INSERT INTO ot VALUES (7);
             CREATE VIEW ov AS SELECT n FROM ot;
             CREATE TRIGGER ov_ins INSTEAD OF INSERT ON ov BEGIN INSERT INTO ot VALUES (new.n); END;",
        )
        .await;
        let mut config = sample_sqlite("s", &dir.path().join("main.db").to_string_lossy());
        config.attached = vec![AttachedDatabase { alias: "other".into(), path: dir.path().join("other.db").to_string_lossy().into() }];
        (dir, pool(&config))
    }

    #[test]
    fn the_definition_is_cut_from_the_create_text() {
        assert_eq!(split_view_sql("CREATE VIEW v AS SELECT 1"), Some((None, "SELECT 1".into())));
        assert_eq!(
            split_view_sql("CREATE VIEW IF NOT EXISTS \"main\".\"a (b)\" /* c */ ( x , [y z] ) -- d\nAS\n  SELECT 1, 2 -- e"),
            Some((Some("x , [y z]".into()), "SELECT 1, 2 -- e".into()))
        );
        assert_eq!(split_view_sql("CREATE TEMP VIEW [v] AS WITH q AS (SELECT 1) SELECT * FROM q"), Some((None, "WITH q AS (SELECT 1) SELECT * FROM q".into())));
        assert_eq!(split_view_sql("CREATE VIEW v"), None);
    }

    #[test]
    fn column_lists_and_triggers() {
        assert!(valid_column_list("a, \"b c\", [d], `e`"));
        assert!(!valid_column_list("\"a"), "an unclosed quote would run on into the query");
        assert!(!valid_column_list("[a"));
        assert_eq!(column_list_sql("a, \"b c\", [select], `Ok`"), "a, \"b c\", \"select\", Ok");
        assert!(!valid_column_list("a) AS SELECT 1; DROP TABLE t; CREATE VIEW w (a"));
        assert!(!valid_column_list("a,"));
        assert_eq!(
            qualify_trigger("CREATE TRIGGER IF NOT EXISTS v_ins INSTEAD OF INSERT ON v BEGIN SELECT 1; END", "other"),
            "CREATE TRIGGER IF NOT EXISTS \"other\".v_ins INSTEAD OF INSERT ON v BEGIN SELECT 1; END"
        );
        assert_eq!(qualify_trigger("CREATE TRIGGER o.t INSTEAD OF DELETE ON v BEGIN SELECT 1; END", "main"), "CREATE TRIGGER o.t INSTEAD OF DELETE ON v BEGIN SELECT 1; END");
        assert_eq!(qualify_trigger("CREATE VIEW v AS SELECT 1", "other"), "CREATE VIEW \"other\".v AS SELECT 1");
    }

    #[test]
    fn plans_are_indented_by_parent() {
        let rows = [(2, 0, "SCAN t".to_string()), (5, 0, "CORRELATED SCALAR SUBQUERY 1".into()), (8, 5, "SCAN u".into())];
        assert_eq!(plan_tree(rows.into_iter()), ["SCAN t", "CORRELATED SCALAR SUBQUERY 1", "  SCAN u"]);
    }

    #[tokio::test]
    async fn a_view_loads_and_saves_back_unchanged() {
        let (_dir, pool) = fixture().await;
        let design = load_view_design(&pool, "main", "V").await.unwrap();
        assert_eq!((design.name.as_str(), design.column_names.as_deref(), design.definition.as_str()), ("v", Some("x, y"), "SELECT a, b FROM t"));
        assert_eq!(design.triggers.len(), 3);
        assert!(generate_view_ddl(Some(&design), &design, &design.triggers).is_empty());
        let saved = save_view_design(&pool, Some(&design), &design).await.unwrap();
        assert_eq!(saved, design, "nothing to run");
    }

    #[tokio::test]
    async fn a_changed_view_keeps_its_trigger_and_reports_views_it_broke() {
        let (_dir, pool) = fixture().await;
        let original = load_view_design(&pool, "main", "v").await.unwrap();
        let edited = ViewDesign { column_names: Some("x, z".into()), definition: "SELECT a, b FROM t WHERE a > 1".into(), ..original.clone() };
        let saved = save_view_design(&pool, Some(&original), &edited).await.unwrap();
        assert_eq!((saved.column_names.as_deref(), saved.definition.as_str()), (Some("x, z"), "SELECT a, b FROM t WHERE a > 1"));
        assert_eq!(saved.triggers, original.triggers, "the trigger was run again");
        // reads_v reads column y, which is gone, and so does the trigger; was_broken was
        // broken before and isn't blamed.
        assert_eq!(
            saved.warnings,
            [
                "View reads_v no longer works: no such column: y",
                "Trigger v_del no longer works: no such column: old.y",
                "Trigger v_ins no longer works: no such column: new.y",
                "Trigger v_upd no longer works: no such column: y",
            ]
        );

        // A change that keeps the columns keeps the trigger working.
        let original = saved;
        let edited = ViewDesign { column_names: Some("x, y".into()), ..original.clone() };
        let saved = save_view_design(&pool, Some(&original), &edited).await.unwrap();
        assert!(saved.warnings.is_empty(), "{:?}", saved.warnings);
        // A connection that last loaded the schema while the trigger was broken fails to
        // prepare an insert through it ("no such column: new.y") until a statement that reads
        // the database makes it reload: SQLite checks the schema when a statement runs, and
        // this one never gets that far. Every connection works once it has read something.
        let mut held = Vec::new();
        for _ in 0..4 {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::raw_sql("SELECT count(*) FROM sqlite_schema; SAVEPOINT p; INSERT INTO v VALUES (9, 'z'); ROLLBACK TO p; RELEASE p")
                .execute(&mut *conn)
                .await
                .unwrap();
            held.push(conn);
        }
    }

    #[tokio::test]
    async fn a_save_in_an_attached_database_keeps_its_trigger_there() {
        let (_dir, pool) = fixture().await;
        let original = load_view_design(&pool, "other", "ov").await.unwrap();
        let edited = ViewDesign { definition: "SELECT n FROM ot WHERE n > 0".into(), ..original.clone() };
        let saved = save_view_design(&pool, Some(&original), &edited).await.unwrap();
        assert_eq!(saved.triggers.len(), 1);
        sqlx::raw_sql("INSERT INTO other.ov VALUES (8)").execute(&pool).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM other.ot").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn a_failed_save_leaves_the_view_as_it_was() {
        let (_dir, pool) = fixture().await;
        let original = load_view_design(&pool, "main", "v").await.unwrap();
        let broken = ViewDesign { definition: "SELECT a, b FROM nowhere".into(), ..original.clone() };
        let e = save_view_design(&pool, Some(&original), &broken).await.unwrap_err();
        assert!(e.contains("no such table: nowhere"), "{e}");
        assert_eq!(load_view_design(&pool, "main", "v").await.unwrap(), original, "view and trigger as they were");

        let tail = ViewDesign { definition: "SELECT 1; DROP TABLE t".into(), ..original.clone() };
        assert!(save_view_design(&pool, Some(&original), &tail).await.unwrap_err().starts_with("The definition must be a single query"));
        let columns = ViewDesign { column_names: Some("x) AS SELECT 1; DROP TABLE t; CREATE VIEW w (x".into()), ..original.clone() };
        assert!(save_view_design(&pool, Some(&original), &columns).await.unwrap_err().starts_with("The column list"));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM t").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn a_new_view_is_created() {
        let (_dir, pool) = fixture().await;
        let design = ViewDesign { schema: "other".into(), name: "big".into(), definition: "SELECT n FROM ot".into(), ..Default::default() };
        let saved = save_view_design(&pool, None, &design).await.unwrap();
        assert_eq!((saved.schema.as_str(), saved.name.as_str(), saved.definition.as_str()), ("other", "big", "SELECT n FROM ot"));
    }

    #[tokio::test]
    async fn preview_and_explain_only_read() {
        let (_dir, pool) = fixture().await;
        let result = preview_rows(&pool, "SELECT a, b FROM t ORDER BY a;").await.unwrap();
        assert_eq!(result.columns, ["a", "b"]);
        assert_eq!(result.rows, [vec![Some("1".to_string()), Some("x".into())], vec![Some("2".into()), Some("y".into())]]);
        assert!(!result.truncated);
        let empty = preview_rows(&pool, "SELECT a AS only FROM t WHERE 0").await.unwrap();
        assert_eq!((empty.columns.as_slice(), empty.rows.len()), (&["only".to_string()][..], 0));

        assert!(preview_rows(&pool, "SELECT 1); DELETE FROM t; SELECT (1").await.is_err());
        assert!(explain(&pool, "DELETE FROM t").await.is_err());
        let plan = explain(&pool, "SELECT * FROM t WHERE a IN (SELECT x FROM v)").await.unwrap();
        assert!(plan.iter().any(|l| l.starts_with("  ")), "{plan:?}");

        // Every pooled connection still writes: none was left read-only or mid-transaction.
        let mut held = Vec::new();
        for _ in 0..4 {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::raw_sql("INSERT INTO t VALUES (3, 'w')").execute(&mut *conn).await.unwrap();
            held.push(conn);
        }
    }

    #[tokio::test]
    async fn a_read_scope_refuses_writes_and_is_undone() {
        let (_dir, pool) = fixture().await;
        let mut conn = pool.acquire().await.unwrap();
        begin_read(&mut conn).await.unwrap();
        let e = sqlx::raw_sql("INSERT INTO t VALUES (5, 'u')").execute(&mut *conn).await.unwrap_err();
        assert!(err(e).contains("readonly"), "query_only stops a write");
        end_read(&mut conn).await;
        sqlx::raw_sql("INSERT INTO t VALUES (5, 'u')").execute(&mut *conn).await.unwrap();
    }

    #[tokio::test]
    async fn a_column_list_cant_carry_sql_into_the_save() {
        let (_dir, pool) = fixture().await;
        let design = ViewDesign {
            schema: "main".into(),
            name: "sneaky".into(),
            column_names: Some("\"a".into()),
            definition: "SELECT '\") AS SELECT 1; DROP TABLE t; --'".into(),
            ..Default::default()
        };
        assert!(save_view_design(&pool, None, &design).await.unwrap_err().starts_with("The column list"));
        // Even past the check, the list is rebuilt from its names.
        assert_eq!(generate_view_ddl(None, &design, &[])[0], "CREATE VIEW \"main\".\"sneaky\" (a) AS\nSELECT '\") AS SELECT 1; DROP TABLE t; --'");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM t").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn the_read_guard_sees_a_column_another_connection_added() {
        let (_dir, pool) = fixture().await;
        // Every connection loads the schema, then one of them adds a column.
        let mut held = Vec::new();
        for _ in 0..4 {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::raw_sql("SELECT count(*) FROM t").execute(&mut *conn).await.unwrap();
            held.push(conn);
        }
        sqlx::raw_sql("ALTER TABLE t ADD COLUMN c").execute(&mut *held[0]).await.unwrap();
        for conn in &mut held[1..] {
            check_single_read(conn, "SELECT c FROM t").await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_long_preview_is_stopped() {
        let (_dir, pool) = fixture().await;
        let slow = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
        let began = Instant::now();
        let e = preview_rows(&pool, slow).await.unwrap_err();
        assert!(e.starts_with("Stopped after"), "{e}");
        assert!(began.elapsed() < READ_TIMEOUT + Duration::from_secs(2));
        sqlx::raw_sql("INSERT INTO t VALUES (4, 'v')").execute(&pool).await.unwrap();
    }
}
