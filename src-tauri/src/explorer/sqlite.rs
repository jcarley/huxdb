//! SQLite catalog reads behind the object tree and the object lists. A
//! "database" here is an attached database's alias (`main` is the file
//! itself), and it stands in for the schema too; `temp` is never shown.

use std::time::{Duration, Instant};

use sqlx::{AssertSqlSafe, SqliteConnection, SqlitePool};

use super::model::{
    CatalogColumn, CatalogFunction, CatalogRelation, CatalogSchema, CompletionCatalog, IndexInfo, RelationKind, RowCount, SchemaObjects, TableInfo,
    TriggerInfo, ViewInfo,
};
use crate::sql::quote_ident;

/// How long one table's `count(*)` may run before its Rows cell stays blank.
const COUNT_TIMEOUT: Duration = Duration::from_secs(1);
/// How long one pass over a database's tables may run in all.
const COUNT_BUDGET: Duration = Duration::from_secs(5);

fn err(e: sqlx::Error) -> String {
    match e.as_database_error() {
        Some(db) => db.message().to_string(),
        None => e.to_string(),
    }
}

/// `main` and the attached databases, in attach order.
pub async fn list_databases(pool: &SqlitePool) -> Result<Vec<String>, String> {
    sqlx::query_scalar("SELECT name FROM pragma_database_list WHERE name <> 'temp' ORDER BY seq")
        .fetch_all(pool)
        .await
        .map_err(err)
}

/// Whether SQLite would read `name` as written: a plain identifier that isn't
/// one of its keywords. Otherwise completion inserts it quoted.
fn plain_name(name: &str) -> bool {
    let mut chars = name.chars();
    let simple = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    // SAFETY: a pure lookup in SQLite's keyword table, over the given bytes.
    simple && unsafe { libsqlite3_sys::sqlite3_keyword_check(name.as_ptr().cast(), name.len() as i32) } == 0
}

fn quoted(name: &str) -> Option<String> {
    (!plain_name(name)).then(|| quote_ident(name))
}

/// SQLite's functions: one entry per name and number of arguments, which is
/// all `pragma_function_list` says about them. Their names go in bare: SQLite
/// reads `replace(` or `like(` as a call even though they're keywords.
async fn catalog_functions(conn: &mut SqliteConnection) -> Result<Vec<CatalogFunction>, String> {
    let rows: Vec<(String, i64, bool)> = sqlx::query_as("SELECT name, narg, max(builtin) FROM pragma_function_list GROUP BY name, narg ORDER BY name, narg")
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
    Ok(rows
        .into_iter()
        .map(|(name, narg, builtin)| {
            let (arguments, max_args, variadic) = match narg {
                n if n < 0 => ("…".to_string(), 1, true),
                n => ((1..=n).map(|i| format!("arg{i}")).collect::<Vec<_>>().join(", "), n as i32, false),
            };
            let min_args = if variadic { 0 } else { max_args };
            CatalogFunction { quoted: None, name, arguments, result: None, min_args, max_args, variadic, system: builtin }
        })
        .collect())
}

/// What code completion knows: every database's tables, views and columns,
/// with `database` first in the search order, and SQLite's functions, which
/// belong to no database and are listed under `main`.
pub async fn completion_catalog(pool: &SqlitePool, database: &str) -> Result<CompletionCatalog, String> {
    let mut conn = pool.acquire().await.map_err(err)?;
    let databases: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_database_list WHERE name <> 'temp' ORDER BY seq")
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
    let mut schemas = Vec::new();
    for name in &databases {
        let listed: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT name, type FROM pragma_table_list WHERE schema = ?1 AND name NOT IN {CATALOG} ORDER BY name"
        )))
        .bind(name)
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
        let mut relations = Vec::new();
        for (table, kind) in listed {
            // A view over a dropped table can't be read; it's listed without columns.
            let columns: Vec<(String, String)> = sqlx::query_as("SELECT name, type FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid")
                .bind(&table)
                .bind(name)
                .fetch_all(&mut *conn)
                .await
                .unwrap_or_default();
            let columns = columns.into_iter().map(|(column, data_type)| CatalogColumn { quoted: quoted(&column), name: column, data_type }).collect();
            let kind = if kind == "view" { RelationKind::View } else { RelationKind::Table };
            relations.push(CatalogRelation { quoted: quoted(&table), name: table, kind, columns });
        }
        let functions = if name == "main" { catalog_functions(&mut conn).await? } else { Vec::new() };
        schemas.push(CatalogSchema { quoted: quoted(name), name: name.clone(), relations, functions });
    }
    let mut search_path: Vec<String> = databases.iter().filter(|d| d.eq_ignore_ascii_case(database)).cloned().collect();
    search_path.extend(databases.iter().filter(|d| !d.eq_ignore_ascii_case(database)).cloned());
    Ok(CompletionCatalog { search_path, schemas, ignore_case: true })
}

/// The catalog tables themselves aren't listed: they're what every list reads.
const CATALOG: &str = "('sqlite_schema', 'sqlite_temp_schema')";

/// Tables (`table`, `virtual`, `shadow`) and views of `schema`, with
/// `pragma_table_list`'s `wr` and `strict` flags.
async fn relations(pool: &SqlitePool, schema: &str) -> Result<Vec<(String, String, bool, bool)>, String> {
    let sql = format!(
        "SELECT name, type, wr, strict FROM pragma_table_list
         WHERE schema = ?1 AND type IN ('table', 'virtual', 'shadow', 'view') AND name NOT IN {CATALOG}
         ORDER BY name"
    );
    sqlx::query_as(AssertSqlSafe(sql)).bind(schema).fetch_all(pool).await.map_err(err)
}

/// Rows of `schema`'s `sqlite_schema` of one type: (name, table).
async fn schema_rows(pool: &SqlitePool, schema: &str, kind: &str) -> Result<Vec<(String, String, Option<String>)>, String> {
    let sql = format!("SELECT name, tbl_name, sql FROM {}.sqlite_schema WHERE type = ?1 ORDER BY name", quote_ident(schema));
    sqlx::query_as(AssertSqlSafe(sql)).bind(kind).fetch_all(pool).await.map_err(err)
}

/// Indexes SQLite makes for a PRIMARY KEY or UNIQUE constraint; they belong to
/// the table's definition, not to the Indexes group.
fn is_auto_index(name: &str) -> bool {
    name.starts_with("sqlite_autoindex_")
}

fn is_system(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("sqlite_")
}

pub async fn list_schema_objects(pool: &SqlitePool, schema: &str) -> Result<SchemaObjects, String> {
    let mut objects = SchemaObjects::default();
    for (name, kind, _, _) in relations(pool, schema).await? {
        if kind == "view" {
            objects.views.push(name);
        } else {
            objects.tables.push(name);
        }
    }
    objects.indexes = schema_rows(pool, schema, "index").await?.into_iter().map(|r| r.0).filter(|n| !is_auto_index(n)).collect();
    objects.triggers = schema_rows(pool, schema, "trigger").await?.into_iter().map(|r| r.0).collect();
    Ok(objects)
}

fn table_kind(kind: &str, without_rowid: bool, strict: bool) -> String {
    match (kind, without_rowid, strict) {
        ("virtual", ..) => "Virtual".into(),
        ("shadow", ..) => "Shadow".into(),
        (_, true, true) => "WITHOUT ROWID, STRICT".into(),
        (_, true, false) => "WITHOUT ROWID".into(),
        (_, false, true) => "STRICT".into(),
        _ => "Normal".into(),
    }
}

/// The Tables list, without row counts (see [`count_rows`]).
pub async fn list_tables(pool: &SqlitePool, schema: &str) -> Result<Vec<TableInfo>, String> {
    Ok(relations(pool, schema)
        .await?
        .into_iter()
        .filter(|(_, kind, ..)| kind != "view")
        .map(|(name, kind, wr, strict)| TableInfo {
            system_table: is_system(&name) || kind == "shadow",
            kind: Some(table_kind(&kind, wr, strict)),
            name,
            rows: None,
            oid: None,
            owner: None,
            comment: None,
        })
        .collect())
}

pub async fn list_views(pool: &SqlitePool, schema: &str) -> Result<Vec<ViewInfo>, String> {
    Ok(relations(pool, schema)
        .await?
        .into_iter()
        .filter(|(_, kind, ..)| kind == "view")
        .map(|(name, ..)| ViewInfo { system_view: is_system(&name), name, oid: None, owner: None, comment: None })
        .collect())
}

pub async fn list_indexes(pool: &SqlitePool, schema: &str) -> Result<Vec<IndexInfo>, String> {
    // pragma_index_info lists key columns only; an expression has no name.
    let sql = format!(
        "SELECT s.name, s.tbl_name, l.\"unique\", l.partial,
                (SELECT group_concat(coalesce(i.name, '<expression>'), ', ' ORDER BY i.seqno)
                 FROM pragma_index_info(s.name, ?1) i)
         FROM {}.sqlite_schema s JOIN pragma_index_list(s.tbl_name, ?1) l ON l.name = s.name
         WHERE s.type = 'index'
         ORDER BY s.name",
        quote_ident(schema)
    );
    let rows: Vec<(String, String, bool, bool, Option<String>)> =
        sqlx::query_as(AssertSqlSafe(sql)).bind(schema).fetch_all(pool).await.map_err(err)?;
    Ok(rows
        .into_iter()
        .filter(|(name, ..)| !is_auto_index(name))
        .map(|(name, table, unique, partial, columns)| IndexInfo { name, table, unique, columns: columns.unwrap_or_default(), partial })
        .collect())
}

pub async fn list_triggers(pool: &SqlitePool, schema: &str) -> Result<Vec<TriggerInfo>, String> {
    Ok(schema_rows(pool, schema, "trigger")
        .await?
        .into_iter()
        .map(|(name, table, sql)| {
            let (timing, event) = trigger_timing_event(sql.as_deref().unwrap_or(""));
            TriggerInfo { name, table, timing, event }
        })
        .collect())
}

/// Each table's `count(*)`, one at a time on one connection so the pool keeps
/// room for other work. A count past [`COUNT_TIMEOUT`] is interrupted by a
/// progress handler, and it or any failed count (a virtual table whose
/// module isn't built in) is `None`. The whole pass stops at [`COUNT_BUDGET`]
/// and leaves the rest `None`, because the list can't call it off and a
/// list opened again starts another.
pub async fn count_rows(pool: &SqlitePool, schema: &str) -> Result<Vec<RowCount>, String> {
    let tables = list_tables(pool, schema).await?;
    let mut conn = pool.acquire().await.map_err(err)?;
    let counted = count_on(&mut conn, schema, tables.into_iter().map(|t| t.name), COUNT_TIMEOUT, COUNT_BUDGET).await;
    if counted.is_err() {
        // A progress handler may be left on it.
        conn.close_on_drop();
    }
    counted
}

async fn count_on(
    conn: &mut SqliteConnection,
    schema: &str,
    tables: impl Iterator<Item = String>,
    timeout: Duration,
    budget: Duration,
) -> Result<Vec<RowCount>, String> {
    let pass_deadline = Instant::now() + budget;
    let mut counts = Vec::new();
    for name in tables {
        let now = Instant::now();
        if now >= pass_deadline {
            counts.push(RowCount { name, rows: None });
            continue;
        }
        let deadline = (now + timeout).min(pass_deadline);
        conn.lock_handle().await.map_err(err)?.set_progress_handler(1000, move || Instant::now() < deadline);
        // `WHERE 1` turns SQLite's one-opcode count, which no progress handler
        // can stop, into a scan the handler checks as it goes.
        let sql = format!("SELECT count(*) FROM {}.{} WHERE 1", quote_ident(schema), quote_ident(&name));
        let rows = sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql)).fetch_one(&mut *conn).await.ok();
        // A handler left behind would cut short whatever runs next on this
        // connection; the caller closes it if this fails.
        conn.lock_handle().await.map_err(err)?.remove_progress_handler();
        counts.push(RowCount { name, rows });
    }
    Ok(counts)
}

/// A trigger's timing and event, read from its `CREATE TRIGGER` text:
/// `CREATE [TEMP] TRIGGER [IF NOT EXISTS] [schema.]name [BEFORE | AFTER |
/// INSTEAD OF] (DELETE | INSERT | UPDATE [OF columns]) ON …`. Timing defaults
/// to `BEFORE`, as SQLite's does.
fn trigger_timing_event(sql: &str) -> (String, String) {
    let tokens = tokens(sql);
    let upper = |i: usize| tokens.get(i).map(|t| t.to_ascii_uppercase()).unwrap_or_default();
    let Some(mut i) = (0..tokens.len()).find(|&i| upper(i) == "TRIGGER") else {
        return (String::new(), String::new());
    };
    i += 1;
    if upper(i) == "IF" {
        i += 3; // IF NOT EXISTS
    }
    i += 1; // name
    if upper(i) == "." {
        i += 2; // schema.name
    }
    let timing = match upper(i).as_str() {
        "BEFORE" | "AFTER" => {
            i += 1;
            upper(i - 1)
        }
        "INSTEAD" => {
            i += 2;
            "INSTEAD OF".into()
        }
        _ => "BEFORE".into(),
    };
    let mut event = upper(i);
    if event == "UPDATE" && upper(i + 1) == "OF" {
        let columns: Vec<&str> = tokens[i + 2..].iter().map(String::as_str).take_while(|t| !t.eq_ignore_ascii_case("ON")).filter(|t| *t != ",").collect();
        event = format!("UPDATE OF {}", columns.join(", "));
    }
    (timing, event)
}

/// Words, quoted names (unquoted) and single punctuation characters, with
/// comments and whitespace dropped. Enough for a statement's head.
fn tokens(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if matches!(c, '"' | '`' | '[' | '\'') {
            let close = if c == '[' { ']' } else { c };
            let mut text = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == close {
                    // A doubled quote is one quote character, except in brackets.
                    if close != ']' && chars.get(i + 1) == Some(&close) {
                        text.push(close);
                        i += 2;
                        continue;
                    }
                    break;
                }
                text.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push(text);
        } else if c.is_alphanumeric() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else {
            out.push(c.to_string());
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::model::{AttachedDatabase, sample_sqlite};
    use crate::connections::sqlite::{connect, pool, tests::make_db};

    #[test]
    fn trigger_heads_are_read() {
        let cases = [
            ("CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END", ("AFTER", "INSERT")),
            ("create trigger if not exists main.\"a b\" before delete on x begin select 1; end", ("BEFORE", "DELETE")),
            ("CREATE TEMP TRIGGER [x y] INSTEAD OF UPDATE ON v BEGIN SELECT 1; END", ("INSTEAD OF", "UPDATE")),
            ("CREATE TRIGGER t UPDATE OF a, \"b c\" ON x BEGIN SELECT 1; END", ("BEFORE", "UPDATE OF a, b c")),
            ("CREATE TRIGGER /* c */ `after` -- x\n AFTER UPDATE ON x BEGIN SELECT 1; END", ("AFTER", "UPDATE")),
        ];
        for (sql, (timing, event)) in cases {
            assert_eq!(trigger_timing_event(sql), (timing.to_string(), event.to_string()), "{sql}");
        }
    }

    async fn fixture() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        make_db(
            &dir.path().join("main.db"),
            "CREATE TABLE plain (id INTEGER PRIMARY KEY, name TEXT UNIQUE);
             CREATE TABLE kv (k TEXT PRIMARY KEY, v) WITHOUT ROWID;
             CREATE TABLE typed (n INTEGER) STRICT;
             CREATE TABLE both_ (k INTEGER PRIMARY KEY, v ANY) STRICT, WITHOUT ROWID;
             CREATE TABLE seq (id INTEGER PRIMARY KEY AUTOINCREMENT);
             INSERT INTO seq DEFAULT VALUES;
             CREATE VIRTUAL TABLE docs USING fts5(body);
             CREATE VIEW names AS SELECT name FROM plain;
             CREATE INDEX plain_name_lower ON plain (lower(name), id);
             CREATE UNIQUE INDEX typed_n ON typed (n) WHERE n > 0;
             CREATE TRIGGER plain_ins AFTER INSERT ON plain BEGIN SELECT 1; END;
             INSERT INTO plain (name) VALUES ('a'), ('b'), ('c');",
        )
        .await;
        make_db(
            &dir.path().join("other.db"),
            "CREATE TABLE elsewhere (x);
             CREATE VIEW ev AS SELECT x FROM elsewhere;
             CREATE INDEX elsewhere_x ON elsewhere (x);
             CREATE TRIGGER ev_ins INSTEAD OF INSERT ON ev BEGIN SELECT 1; END;",
        )
        .await;
        let mut config = sample_sqlite("s", &dir.path().join("main.db").to_string_lossy());
        config.attached = vec![AttachedDatabase { alias: "other".into(), path: dir.path().join("other.db").to_string_lossy().into() }];
        (dir, pool(&config))
    }

    #[tokio::test]
    async fn the_completion_catalog_covers_every_database_and_quotes_keywords() {
        let (_dir, pool) = fixture().await;
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql("CREATE TABLE \"Mixed Case\" (\"order\" TEXT, Ok INTEGER, [two words])").execute(&mut *conn).await.unwrap();
        drop(conn);

        let catalog = completion_catalog(&pool, "other").await.unwrap();
        assert!(catalog.ignore_case);
        assert_eq!(catalog.search_path, ["other", "main"], "the tab's database is searched first");
        let main = &catalog.schemas[0];
        let names: Vec<_> = main.relations.iter().map(|r| r.name.as_str()).collect();
        assert!(names.contains(&"plain") && names.contains(&"names") && !names.contains(&"sqlite_schema"), "{names:?}");
        assert_eq!(main.relations.iter().find(|r| r.name == "names").unwrap().kind, RelationKind::View);
        let mixed = main.relations.iter().find(|r| r.name == "Mixed Case").unwrap();
        assert_eq!(mixed.quoted.as_deref(), Some("\"Mixed Case\""));
        let columns: Vec<_> = mixed.columns.iter().map(|c| (c.name.as_str(), c.quoted.as_deref(), c.data_type.as_str())).collect();
        assert_eq!(columns, [("order", Some("\"order\""), "TEXT"), ("Ok", None, "INTEGER"), ("two words", Some("\"two words\""), "")]);
        let other = &catalog.schemas[1];
        assert_eq!((other.name.as_str(), other.relations.len(), other.functions.len()), ("other", 2, 0));

        let substr: Vec<_> = main.functions.iter().filter(|f| f.name == "substr").map(|f| (f.min_args, f.max_args)).collect();
        assert_eq!(substr, [(2, 2), (3, 3)]);
        let printf = main.functions.iter().find(|f| f.name == "printf").unwrap();
        assert!(printf.variadic && printf.min_args == 0 && printf.system);
        let replace = main.functions.iter().find(|f| f.name == "replace").unwrap();
        assert_eq!(replace.quoted, None, "a keyword, but a call reads it bare");
    }

    #[tokio::test]
    async fn the_tree_lists_each_database_and_its_objects() {
        let (_dir, pool) = fixture().await;
        assert_eq!(list_databases(&pool).await.unwrap(), ["main", "other"]);

        let main = list_schema_objects(&pool, "main").await.unwrap();
        assert_eq!(main.views, ["names"]);
        // FTS5's shadow tables are listed, as system tables in the list below.
        for name in ["plain", "kv", "typed", "both_", "seq", "sqlite_sequence", "docs", "docs_data", "docs_config"] {
            assert!(main.tables.contains(&name.to_string()), "{name} in {:?}", main.tables);
        }
        assert!(!main.tables.iter().any(|t| t == "sqlite_schema"));
        assert_eq!(main.indexes, ["plain_name_lower", "typed_n"]);
        assert_eq!(main.triggers, ["plain_ins"]);

        let other = list_schema_objects(&pool, "other").await.unwrap();
        assert_eq!((other.tables, other.views), (vec!["elsewhere".to_string()], vec!["ev".to_string()]));
        assert_eq!((other.indexes, other.triggers), (vec!["elsewhere_x".to_string()], vec!["ev_ins".to_string()]));
    }

    #[tokio::test]
    async fn the_lists_describe_tables_indexes_and_triggers() {
        let (_dir, pool) = fixture().await;
        let tables = list_tables(&pool, "main").await.unwrap();
        let find = |name: &str| tables.iter().find(|t| t.name == name).unwrap();
        assert_eq!(find("plain").kind.as_deref(), Some("Normal"));
        assert_eq!(find("kv").kind.as_deref(), Some("WITHOUT ROWID"));
        assert_eq!(find("typed").kind.as_deref(), Some("STRICT"));
        assert_eq!(find("both_").kind.as_deref(), Some("WITHOUT ROWID, STRICT"));
        assert_eq!(find("docs").kind.as_deref(), Some("Virtual"));
        assert_eq!(find("docs_data").kind.as_deref(), Some("Shadow"));
        assert!(find("docs_data").system_table && find("sqlite_sequence").system_table);
        assert!(!find("plain").system_table);

        let views = list_views(&pool, "main").await.unwrap();
        assert_eq!(views.len(), 1);
        assert!(!views[0].system_view);

        let indexes = list_indexes(&pool, "main").await.unwrap();
        assert_eq!(
            indexes,
            [
                IndexInfo { name: "plain_name_lower".into(), table: "plain".into(), unique: false, columns: "<expression>, id".into(), partial: false },
                IndexInfo { name: "typed_n".into(), table: "typed".into(), unique: true, columns: "n".into(), partial: true },
            ]
        );

        let triggers = list_triggers(&pool, "main").await.unwrap();
        assert_eq!(triggers, [TriggerInfo { name: "plain_ins".into(), table: "plain".into(), timing: "AFTER".into(), event: "INSERT".into() }]);

        let other_indexes = list_indexes(&pool, "other").await.unwrap();
        assert_eq!(other_indexes, [IndexInfo { name: "elsewhere_x".into(), table: "elsewhere".into(), unique: false, columns: "x".into(), partial: false }]);
        let other_triggers = list_triggers(&pool, "other").await.unwrap();
        assert_eq!(other_triggers, [TriggerInfo { name: "ev_ins".into(), table: "ev".into(), timing: "INSTEAD OF".into(), event: "INSERT".into() }]);
        assert_eq!(list_tables(&pool, "other").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn row_counts_come_per_table() {
        let (_dir, pool) = fixture().await;
        let counts = count_rows(&pool, "main").await.unwrap();
        let rows = |name: &str| counts.iter().find(|c| c.name == name).unwrap().rows;
        assert_eq!(rows("plain"), Some(3));
        assert_eq!(rows("seq"), Some(1));
        assert_eq!(rows("kv"), Some(0));
        let other = count_rows(&pool, "other").await.unwrap();
        assert_eq!(other, [RowCount { name: "elsewhere".into(), rows: Some(0) }]);
    }

    /// 100,000 rows: enough opcodes for the handler to be asked, unlike `small`'s two.
    async fn big_and_small() -> (tempfile::TempDir, SqliteConnection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.db");
        make_db(
            &path,
            "CREATE TABLE big (x);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
             INSERT INTO big SELECT i FROM n;
             CREATE TABLE small (x);
             INSERT INTO small VALUES (1), (2);",
        )
        .await;
        let conn = connect(&sample_sqlite("s", &path.to_string_lossy())).await.unwrap();
        (dir, conn)
    }

    fn names() -> impl Iterator<Item = String> {
        ["big", "small"].into_iter().map(String::from)
    }

    #[tokio::test]
    async fn a_count_past_its_timeout_is_blank_and_leaves_no_handler_behind() {
        let (_dir, mut conn) = big_and_small().await;
        // Already past the deadline: the handler stops any count that runs long
        // enough to reach it, which a two-row table's doesn't.
        let counts = count_on(&mut conn, "main", names(), Duration::ZERO, COUNT_BUDGET).await.unwrap();
        assert_eq!(counts, [RowCount { name: "big".into(), rows: None }, RowCount { name: "small".into(), rows: Some(2) }]);
        // The same connection runs a long statement afterwards uncut.
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM big WHERE 1").fetch_one(&mut conn).await.unwrap();
        assert_eq!(n, 100_000);
        let counts = count_on(&mut conn, "main", names(), COUNT_TIMEOUT, COUNT_BUDGET).await.unwrap();
        assert_eq!(counts[0].rows, Some(100_000));
    }

    #[tokio::test]
    async fn a_spent_budget_leaves_the_rest_blank() {
        let (_dir, mut conn) = big_and_small().await;
        let counts = count_on(&mut conn, "main", names(), COUNT_TIMEOUT, Duration::ZERO).await.unwrap();
        assert!(counts.iter().all(|c| c.rows.is_none()), "{counts:?}");
    }
}
