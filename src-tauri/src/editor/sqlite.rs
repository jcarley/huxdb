//! SQLite side of the data editor: a table's columns and key, a filtered and
//! sorted page of its rows as text, its row count, and running the statements
//! for a batch of edits. The SQL comes from [`super::sql`] in the SQLite
//! dialect. Reads pass [`check_single_read`] first, since a typed WHERE or a
//! custom condition is the user's SQL.

use sqlx::{AssertSqlSafe, Row, SqliteConnection};

use super::model::{DataColumn, DataPage, DataSource, DataSpec, EditBatch};
use super::session_sqlite::{COUNT_TIMEOUT, CANCELLED, Lease, OpError, PAGE_TIMEOUT, check_single_read, err};
use super::sql::{build_statements, count_sql, filtered, select_page_sql};
use crate::sql::{Dialect, qualified};

/// SQLite's type affinity, from a declared type by its documented rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

fn affinity(declared: &str) -> Affinity {
    let t = declared.to_ascii_uppercase();
    if t.contains("INT") {
        Affinity::Integer
    } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
        Affinity::Text
    } else if t.contains("BLOB") || t.is_empty() {
        Affinity::Blob
    } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// Names a rowid answers to, in the order they're tried.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// Columns of the columns query: name, declared type, not null, has default,
/// primary key position (0 if none), hidden (2 or 3 for generated).
type ColumnRow = (String, String, bool, bool, i64, i64);

/// Loads the table's columns and key: its primary key, or its rowid.
pub async fn load_source(conn: &mut SqliteConnection, schema: &str, table: &str) -> Result<DataSource, String> {
    let found: Option<(String, bool)> = sqlx::query_as("SELECT type, wr FROM pragma_table_list WHERE schema = ?1 AND name = ?2")
        .bind(schema)
        .bind(table)
        .fetch_optional(&mut *conn)
        .await
        .map_err(err)?;
    let without_rowid = match found {
        Some((kind, wr)) if kind != "view" => wr,
        _ => return Err(format!("Table {} no longer exists.", qualified(schema, table))),
    };
    // A virtual table's hidden columns (hidden = 1) aren't in `SELECT *`.
    let rows: Vec<ColumnRow> = sqlx::query_as(
        "SELECT name, type, \"notnull\", dflt_value IS NOT NULL, pk, hidden
         FROM pragma_table_xinfo(?2, ?1) WHERE hidden <> 1 ORDER BY cid",
    )
    .bind(schema)
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    .map_err(err)?;

    let mut keyed: Vec<(i64, String)> = rows.iter().filter(|r| r.4 > 0).map(|r| (r.4, r.0.clone())).collect();
    keyed.sort();
    let mut primary_key: Vec<String> = keyed.into_iter().map(|(_, name)| name).collect();
    // `INTEGER PRIMARY KEY` is the rowid, which SQLite assigns when left out.
    let rowid_alias = (!without_rowid && primary_key.len() == 1)
        .then(|| rows.iter().find(|r| r.0 == primary_key[0]).filter(|r| r.1.eq_ignore_ascii_case("INTEGER")).map(|r| r.0.clone()))
        .flatten();

    let columns: Vec<DataColumn> = rows
        .into_iter()
        .map(|(name, type_name, not_null, has_default, _, hidden)| {
            let affinity = affinity(&type_name);
            let read_only = if hidden >= 2 {
                Some("Generated column".to_string())
            } else if affinity == Affinity::Blob && !type_name.is_empty() {
                Some("Binary data".to_string())
            } else {
                None
            };
            DataColumn {
                has_default: has_default || rowid_alias.as_ref() == Some(&name),
                name,
                nullable: !not_null,
                read_only,
                comparable: true,
                filter_type: String::new(),
                text_like: matches!(affinity, Affinity::Text | Affinity::Blob),
                untyped: affinity == Affinity::Blob,
                type_name,
            }
        })
        .collect();

    let mut row_id = None;
    let mut read_only = None;
    let taken = |n: &str| columns.iter().any(|c| c.name.eq_ignore_ascii_case(n));
    let free_name = ROWID_NAMES.into_iter().find(|n| !taken(n));
    // A rowid table's primary key may hold NULL unless declared NOT NULL (an
    // old SQLite quirk), and NULL matches nothing with `=`, so such a table is
    // keyed by its rowid too; `primary_key` stays for the key marks and sort.
    let nullable_key = !without_rowid
        && rowid_alias.is_none()
        && primary_key.iter().any(|k| columns.iter().any(|c| &c.name == k && c.nullable));
    if nullable_key {
        row_id = free_name.map(String::from);
    } else if primary_key.is_empty() {
        match free_name {
            Some(name) => {
                row_id = Some(name.to_string());
                primary_key = vec![name.to_string()];
            }
            None => {
                read_only = Some("This table has no primary key, and its columns named rowid, _rowid_ and oid hide its rowid, so its rows can't be told apart for editing.".to_string())
            }
        }
    }
    Ok(DataSource { columns, primary_key, read_only, row_id })
}

/// The table's shape and one page of its rows. Runs in a read-only scope that
/// is always rolled back.
pub async fn fetch_page(lease: &mut Lease<'_>, schema: &str, table: &str, spec: &DataSpec, offset: u64, limit: u64) -> Result<DataPage, String> {
    // Unfiltered pages have no limit, so Last works on a large table.
    lease.open_scope(true, filtered(spec).then_some(PAGE_TIMEOUT)).await?;
    let page = read_page(lease, schema, table, spec, offset, limit).await;
    let closed = lease.close_scope(false).await;
    let page = page.map_err(|e| {
        e.text(&format!(
            "The filter took longer than {} seconds, so it was stopped. A narrower filter, or one on an indexed column, may be faster.",
            PAGE_TIMEOUT.as_secs()
        ))
    });
    // A lost transaction says more than the read's own error.
    closed?;
    page
}

async fn read_page(lease: &mut Lease<'_>, schema: &str, table: &str, spec: &DataSpec, offset: u64, limit: u64) -> Result<DataPage, OpError> {
    let source = load_source(lease.conn(), schema, table).await?;
    let (sql, binds) = select_page_sql(Dialect::Sqlite, schema, table, &source, spec, offset, limit)?;
    check_single_read(lease.conn(), &sql).await?;
    let mut query = sqlx::query(AssertSqlSafe(sql)).persistent(false);
    for value in binds {
        query = query.bind(value);
    }
    let fetched = match query.fetch_all(&mut *lease.conn()).await {
        Ok(rows) => rows,
        Err(e) => return Err(lease.op_error(e)),
    };
    let width = source.columns.len();
    let text = |row: &sqlx::sqlite::SqliteRow, i: usize| row.try_get::<Option<String>, _>(i).ok().flatten();
    let rows = fetched.iter().map(|row| (0..width).map(|i| text(row, i)).collect()).collect();
    let row_ids = source.row_id.as_ref().map(|_| fetched.iter().map(|row| text(row, width).unwrap_or_default()).collect());
    Ok(DataPage { source, rows, row_ids })
}

/// The exact number of rows the spec selects, or `None` if counting takes
/// longer than [`COUNT_TIMEOUT`].
pub async fn count_rows(lease: &mut Lease<'_>, schema: &str, table: &str, spec: &DataSpec) -> Result<Option<i64>, String> {
    lease.open_scope(true, Some(COUNT_TIMEOUT)).await?;
    let count = count_in_scope(lease, schema, table, spec).await;
    let closed = lease.close_scope(false).await;
    closed?;
    match count {
        Ok(n) => Ok(Some(n)),
        Err(OpError::Stopped(super::session_sqlite::Stopped::TimedOut)) => Ok(None),
        Err(e) => Err(e.text(CANCELLED)),
    }
}

async fn count_in_scope(lease: &mut Lease<'_>, schema: &str, table: &str, spec: &DataSpec) -> Result<i64, OpError> {
    let source = load_source(lease.conn(), schema, table).await?;
    let (sql, binds) = count_sql(Dialect::Sqlite, schema, table, &source, spec)?;
    check_single_read(lease.conn(), &sql).await?;
    let mut query = sqlx::query_scalar(AssertSqlSafe(sql)).persistent(false);
    for value in binds {
        query = query.bind(value);
    }
    match query.fetch_one(&mut *lease.conn()).await {
        Ok(n) => Ok(n),
        Err(e) => Err(lease.op_error(e)),
    }
}

/// Applies a batch of edits all or nothing: in its own transaction, or inside
/// the user's transaction in a savepoint. Returns the number of rows changed.
pub async fn apply_edits(lease: &mut Lease<'_>, schema: &str, table: &str, batch: &EditBatch) -> Result<u64, String> {
    lease.open_scope(false, None).await?;
    let applied = run_batch(lease, schema, table, batch).await;
    let closed = lease.close_scope(applied.is_ok()).await;
    closed?;
    applied
}

async fn run_batch(lease: &mut Lease<'_>, schema: &str, table: &str, batch: &EditBatch) -> Result<u64, String> {
    // Checked against the table as this connection sees it now.
    let source = load_source(lease.conn(), schema, table).await?;
    let mut changed = 0;
    for statement in build_statements(Dialect::Sqlite, schema, table, &source, batch)? {
        let mut query = sqlx::query(AssertSqlSafe(statement.sql.clone()));
        for value in &statement.binds {
            query = query.bind(value.clone());
        }
        let failed = |message: String| format!("{message}\n\nFailed statement:\n{}", statement.sql);
        let rows = match query.execute(&mut *lease.conn()).await {
            Ok(done) => done.rows_affected(),
            Err(e) => {
                return Err(match lease.op_error(e) {
                    // Stop's error stays exactly CANCELLED, so the UI shows it as a notice.
                    OpError::Stopped(_) => CANCELLED.to_string(),
                    OpError::Failed(message) => failed(message),
                });
            }
        };
        if statement.single_row && rows != 1 {
            return Err(failed(format!(
                "The row was changed or deleted by someone else ({rows} rows matched). Refresh and try again."
            )));
        }
        changed += rows;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use sqlx::SqlitePool;

    use super::*;
    use crate::connections::model::sample_sqlite;
    use crate::connections::sqlite::{pool, tests::make_db};
    use crate::editor::model::{FilterOp, GroupOp, RowUpdate, SortKey};
    use crate::editor::session_sqlite::{LOCKED_MARKER, SqliteSession, TX_ENDED_MARKER};
    use crate::editor::sql::tests::{cell, condition, custom, group, list};

    /// A long read: SQLite counts to a hundred million unless stopped.
    const SLOW: &str = "(SELECT count(*) FROM (WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000000) SELECT i FROM n)) > 0";

    async fn fixture(sql: &str) -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.db");
        make_db(&path, sql).await;
        let pool = pool(&sample_sqlite("s", &path.to_string_lossy()));
        (dir, pool)
    }

    struct Tab {
        session: Arc<SqliteSession>,
        pool: SqlitePool,
    }

    impl Tab {
        fn new(pool: &SqlitePool) -> Self {
            Tab { session: Arc::new(SqliteSession::new("s")), pool: pool.clone() }
        }

        async fn page(&self, table: &str, spec: &DataSpec) -> Result<DataPage, String> {
            fetch_page(&mut self.session.lease(&self.pool).await?, "main", table, spec, 0, 100).await
        }

        async fn count(&self, table: &str, spec: &DataSpec) -> Result<Option<i64>, String> {
            count_rows(&mut self.session.lease(&self.pool).await?, "main", table, spec).await
        }

        async fn apply(&self, table: &str, batch: EditBatch) -> Result<u64, String> {
            apply_edits(&mut self.session.lease(&self.pool).await?, "main", table, &batch).await
        }

        /// The first column of each row.
        async fn firsts(&self, table: &str, spec: &DataSpec) -> Vec<Option<String>> {
            self.page(table, spec).await.unwrap().rows.into_iter().map(|r| r[0].clone()).collect()
        }
    }

    fn filter(node: crate::editor::model::FilterNode) -> DataSpec {
        DataSpec { filter: Some(group(GroupOp::And, vec![node])), ..Default::default() }
    }

    fn update(key: &str, values: Vec<crate::editor::model::CellValue>) -> EditBatch {
        EditBatch { updates: vec![RowUpdate { key: vec![key.into()], values }], ..Default::default() }
    }

    async fn scalar(pool: &SqlitePool, sql: &'static str) -> String {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn the_guard_takes_one_read_only_statement() {
        let (_dir, pool) = fixture("CREATE TABLE t (x)").await;
        let mut conn = pool.acquire().await.unwrap();
        for ok in ["SELECT 1", "SELECT 1;", "SELECT 1; -- done", "SELECT 1 /* a; b */ ;  "] {
            assert_eq!(check_single_read(&mut conn, ok).await, Ok(()), "{ok}");
        }
        for refused in ["SELECT 1; DELETE FROM t", "DELETE FROM t", "VACUUM INTO 'copy.db'", "SELECT 1; SELECT 2", "PRAGMA query_only = OFF; SELECT 1", ""] {
            assert!(check_single_read(&mut conn, refused).await.is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn pages_count_and_sort_with_the_key_last() {
        let (_dir, pool) = fixture(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL, pic BLOB, twice GENERATED ALWAYS AS (price * 2));
             INSERT INTO items (name, price, pic) VALUES ('b', 2.5, x'00ff'), ('a', 1, NULL), ('b', 3, NULL);",
        )
        .await;
        let tab = Tab::new(&pool);
        let page = tab.page("items", &DataSpec::default()).await.unwrap();
        assert_eq!(page.source.primary_key, ["id"]);
        assert_eq!(page.row_ids, None);
        let read_only: Vec<_> = page.source.columns.iter().filter_map(|c| c.read_only.as_ref().map(|r| (c.name.as_str(), r.as_str()))).collect();
        assert_eq!(read_only, [("pic", "Binary data"), ("twice", "Generated column")]);
        assert!(page.source.columns[0].has_default, "INTEGER PRIMARY KEY is assigned by SQLite");
        assert_eq!(page.rows[0], [Some("1".into()), Some("b".into()), Some("2.5".into()), Some("(BLOB, 2 bytes)".into()), Some("5.0".into())]);
        assert_eq!(tab.count("items", &DataSpec::default()).await, Ok(Some(3)));

        let by_name = DataSpec { sort: vec![SortKey { column: "name".into(), descending: true }], ..Default::default() };
        assert_eq!(tab.firsts("items", &by_name).await, [Some("1".into()), Some("3".into()), Some("2".into())]);
        // A typed ORDER BY sorts real values, not their text.
        let typed = DataSpec { order_sql: Some("price DESC".into()), ..Default::default() };
        assert_eq!(tab.firsts("items", &typed).await, [Some("3".into()), Some("1".into()), Some("2".into())]);
    }

    #[tokio::test]
    async fn tables_without_a_primary_key_are_keyed_by_rowid() {
        let (_dir, pool) = fixture(
            "CREATE TABLE plain (a TEXT);
             INSERT INTO plain VALUES ('x'), ('y');
             CREATE TABLE shadowed (rowid TEXT, b);
             INSERT INTO shadowed VALUES ('r1', 1);
             CREATE TABLE hidden (rowid, _rowid_, oid);
             INSERT INTO hidden VALUES (1, 2, 3);",
        )
        .await;
        let tab = Tab::new(&pool);
        let page = tab.page("plain", &DataSpec::default()).await.unwrap();
        assert_eq!((page.source.primary_key.clone(), page.source.row_id.clone()), (vec!["rowid".to_string()], Some("rowid".to_string())));
        assert_eq!(page.row_ids, Some(vec!["1".into(), "2".into()]));
        assert_eq!(page.rows, [[Some("x".to_string())], [Some("y".to_string())]]);
        assert_eq!(tab.apply("plain", update("2", vec![cell("a", Some("z"))])).await, Ok(1));
        let deleted = EditBatch { deletes: vec![vec!["1".into()]], ..Default::default() };
        assert_eq!(tab.apply("plain", deleted).await, Ok(1));
        assert_eq!(tab.firsts("plain", &DataSpec::default()).await, [Some("z".into())]);

        let page = tab.page("shadowed", &DataSpec::default()).await.unwrap();
        assert_eq!(page.source.row_id.as_deref(), Some("_rowid_"));
        assert_eq!(page.row_ids, Some(vec!["1".into()]));
        assert_eq!(page.rows[0][0].as_deref(), Some("r1"), "the column named rowid is the table's own");
        assert_eq!(tab.apply("shadowed", update("1", vec![cell("rowid", Some("r2"))])).await, Ok(1));

        let page = tab.page("hidden", &DataSpec::default()).await.unwrap();
        assert!(page.source.read_only.is_some());
        assert!(tab.apply("hidden", update("1", vec![cell("oid", Some("9"))])).await.is_err());
    }

    #[tokio::test]
    async fn bound_text_meets_each_affinity_without_changing_storage_classes() {
        let (_dir, pool) = fixture(
            "CREATE TABLE i (k INTEGER PRIMARY KEY, v INTEGER);
             CREATE TABLE r (k REAL NOT NULL PRIMARY KEY, v REAL);
             CREATE TABLE n (k NUMERIC NOT NULL PRIMARY KEY, v NUMERIC);
             CREATE TABLE t (k TEXT NOT NULL PRIMARY KEY, v TEXT);
             CREATE TABLE s (k INTEGER PRIMARY KEY, v INT) STRICT;
             CREATE TABLE u (k NOT NULL PRIMARY KEY, v);
             INSERT INTO i VALUES (5, 5); INSERT INTO r VALUES (5.5, 5.5); INSERT INTO n VALUES (5, 5);
             INSERT INTO t VALUES ('5', '5'); INSERT INTO s VALUES (5, 5);
             INSERT INTO u VALUES (5, 5), ('t', 'x'), (2.5, '007');",
        )
        .await;
        let tab = Tab::new(&pool);
        for (table, key, class) in [("i", "5", "integer"), ("r", "5.5", "real"), ("n", "5", "integer"), ("t", "5", "text"), ("s", "5", "integer"), ("u", "5", "integer")] {
            let eq = filter(condition("v", FilterOp::Eq, Some(if table == "r" { "5.5" } else { "5" })));
            assert_eq!(tab.count(table, &eq).await, Ok(Some(1)), "{table}: = finds the row");
            let new = if table == "r" { "6.5" } else { "6" };
            assert_eq!(tab.apply(table, update(key, vec![cell("v", Some(new))])).await, Ok(1), "{table}: the key matches");
            let sql = format!("SELECT typeof(v) || ':' || v FROM {table} WHERE k = {key}");
            let got: String = sqlx::query_scalar(AssertSqlSafe(sql)).fetch_one(&pool).await.unwrap();
            assert_eq!(got, format!("{class}:{new}"), "{table}");
        }
        // Untyped: text stays text, text that reads back as a number becomes one, and a key matches as shown.
        assert_eq!(tab.apply("u", update("t", vec![cell("v", Some("007"))])).await, Ok(1));
        assert_eq!(tab.apply("u", update("2.5", vec![cell("v", Some("hello"))])).await, Ok(1));
        assert_eq!(scalar(&pool, "SELECT group_concat(typeof(v) || ':' || v, ' ') FROM u").await, "integer:6 text:007 text:hello");
        assert_eq!(tab.count("u", &filter(condition("k", FilterOp::Eq, Some("2.5")))).await, Ok(Some(1)));
        assert_eq!(tab.count("u", &filter(condition("v", FilterOp::Gt, Some("5")))).await, Ok(Some(3)), "a number sorts before any text");
        // A STRICT column refuses text it can't convert.
        assert!(tab.apply("s", update("5", vec![cell("v", Some("abc"))])).await.unwrap_err().contains("cannot store TEXT"));
    }

    #[tokio::test]
    async fn every_filter_operator() {
        let (_dir, pool) = fixture(
            "CREATE TABLE f (id INTEGER PRIMARY KEY, name TEXT, n INTEGER);
             INSERT INTO f (name, n) VALUES ('Apple', 1), ('apricot', 2), ('50% off', 3), ('a_b', 4), ('', 5), (NULL, 6);",
        )
        .await;
        let tab = Tab::new(&pool);
        let ids = |node| {
            let tab = &tab;
            async move { tab.firsts("f", &filter(node)).await.into_iter().map(|v| v.unwrap()).collect::<Vec<_>>().join(",") }
        };
        assert_eq!(ids(condition("name", FilterOp::Contains, Some("AP"))).await, "1,2", "LIKE ignores ASCII case");
        assert_eq!(ids(condition("name", FilterOp::BeginsWith, Some("50%"))).await, "3");
        assert_eq!(ids(condition("name", FilterOp::Contains, Some("_"))).await, "4", "_ is literal");
        assert_eq!(ids(condition("name", FilterOp::EndsWith, Some("cot"))).await, "2");
        assert_eq!(ids(condition("n", FilterOp::Contains, Some("5"))).await, "5", "numbers match as text");
        assert_eq!(ids(condition("name", FilterOp::IsNull, None)).await, "6");
        assert_eq!(ids(condition("name", FilterOp::IsNotNull, None)).await, "1,2,3,4,5");
        assert_eq!(ids(condition("name", FilterOp::IsEmpty, None)).await, "5");
        assert_eq!(ids(condition("n", FilterOp::Ne, Some("1"))).await, "2,3,4,5,6");
        assert_eq!(ids(condition("n", FilterOp::Lt, Some("3"))).await, "1,2");
        assert_eq!(ids(condition("n", FilterOp::Ge, Some("5"))).await, "5,6");
        assert_eq!(ids(list("n", FilterOp::Between, &["2", "10"])).await, "2,3,4,5,6", "2 to 10 as numbers, not text");
        assert_eq!(ids(list("n", FilterOp::In, &["1", "", "4"])).await, "1,4");
        assert_eq!(ids(custom("n % 2 = 0")).await, "2,4,6");
        let typed = DataSpec { where_sql: Some("n > 4 -- trailing comment".into()), ..Default::default() };
        assert_eq!(tab.firsts("f", &typed).await.len(), 2);
    }

    #[tokio::test]
    async fn typed_sql_that_would_write_is_refused() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t DEFAULT VALUES;").await;
        let tab = Tab::new(&pool);
        for (where_sql, order_sql) in [
            (Some("1=1) LIMIT 1; DELETE FROM t; --"), None),
            (Some("1=1; DELETE FROM t"), None),
            (None, Some("id LIMIT 1; DELETE FROM t; --")),
            (None, Some("1); DELETE FROM t; SELECT (1")),
        ] {
            let spec = DataSpec { where_sql: where_sql.map(String::from), order_sql: order_sql.map(String::from), ..Default::default() };
            assert!(tab.page("t", &spec).await.is_err(), "{where_sql:?} {order_sql:?}");
            assert!(tab.count("t", &spec).await.is_err() || order_sql.is_some());
        }
        assert_eq!(scalar(&pool, "SELECT CAST(count(*) AS TEXT) FROM t").await, "1");
    }

    #[tokio::test]
    async fn a_failing_statement_undoes_the_whole_batch() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY, u TEXT UNIQUE); INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c');").await;
        let tab = Tab::new(&pool);
        let batch = EditBatch {
            deletes: vec![vec!["3".into()]],
            updates: vec![RowUpdate { key: vec!["1".into()], values: vec![cell("u", Some("b"))] }],
            inserts: vec![vec![cell("u", Some("d"))]],
        };
        let error = tab.apply("t", batch).await.unwrap_err();
        assert!(error.contains("UNIQUE") && error.contains("Failed statement"), "{error}");
        assert_eq!(scalar(&pool, "SELECT group_concat(u) FROM t").await, "a,b,c");
        let missing = tab.apply("t", update("9", vec![cell("u", Some("z"))])).await.unwrap_err();
        assert!(missing.contains("0 rows matched"), "{missing}");
    }

    #[tokio::test]
    async fn begin_transaction_keeps_edits_until_it_ends_and_a_failure_keeps_it_open() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY, u TEXT UNIQUE); INSERT INTO t VALUES (1, 'a'), (2, 'b');").await;
        let tab = Tab::new(&pool);
        tab.session.begin(&pool).await.unwrap();
        assert_eq!(tab.apply("t", update("1", vec![cell("u", Some("x"))])).await, Ok(1));
        assert!(tab.apply("t", update("2", vec![cell("u", Some("x"))])).await.is_err(), "UNIQUE fails in its savepoint");
        // This tab sees its own uncommitted edit; the pool doesn't.
        assert_eq!(tab.firsts("t", &filter(condition("u", FilterOp::Eq, Some("x")))).await, [Some("1".into())]);
        assert_eq!(scalar(&pool, "SELECT group_concat(u) FROM t").await, "a,b");
        tab.session.end(false).await.unwrap();
        assert_eq!(scalar(&pool, "SELECT group_concat(u) FROM t").await, "a,b");

        tab.session.begin(&pool).await.unwrap();
        tab.apply("t", update("1", vec![cell("u", Some("y"))])).await.unwrap();
        tab.session.end(true).await.unwrap();
        assert_eq!(scalar(&pool, "SELECT group_concat(u) FROM t").await, "y,b");
        assert!(tab.session.end(true).await.is_err(), "nothing is open now");
    }

    #[tokio::test]
    async fn a_second_writer_gets_the_lock_message_after_busy_timeout() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 1);").await;
        let (first, second) = (Tab::new(&pool), Tab::new(&pool));
        first.session.begin(&pool).await.unwrap();
        let started = Instant::now();
        let error = second.session.begin(&pool).await.unwrap_err();
        assert!(error.starts_with(LOCKED_MARKER), "{error}");
        assert!(started.elapsed() >= Duration::from_secs(4), "{:?}", started.elapsed());
        // Reading still works beside the writer.
        assert_eq!(second.count("t", &DataSpec::default()).await, Ok(Some(1)));
        first.session.end(false).await.unwrap();
        second.session.begin(&pool).await.unwrap();
        second.session.end(false).await.unwrap();
    }

    #[tokio::test]
    async fn stop_interrupts_a_long_read_and_the_tab_carries_on() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t DEFAULT VALUES;").await;
        let tab = Tab::new(&pool);
        let session = tab.session.clone();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            session.cancel();
        });
        // Unfiltered pages have no timeout, so only Stop ends this one.
        let spec = DataSpec { order_sql: Some(SLOW.into()), ..Default::default() };
        let started = Instant::now();
        assert_eq!(tab.page("t", &spec).await.unwrap_err(), CANCELLED);
        assert!(started.elapsed() < Duration::from_secs(5));
        stopper.await.unwrap();
        assert_eq!(tab.count("t", &DataSpec::default()).await, Ok(Some(1)));
    }

    #[tokio::test]
    async fn a_filtered_page_past_its_timeout_says_so() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t DEFAULT VALUES;").await;
        let tab = Tab::new(&pool);
        let spec = DataSpec { where_sql: Some(SLOW.into()), ..Default::default() };
        let error = tab.page("t", &spec).await.unwrap_err();
        assert!(error.contains("took longer than 2 seconds"), "{error}");
    }

    #[tokio::test]
    async fn stop_during_a_write_in_a_transaction_reports_it_gone() {
        let (_dir, pool) = fixture(&format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v);
             INSERT INTO t VALUES (1, 'a'), (2, 'b');
             CREATE TRIGGER slow AFTER UPDATE OF v ON t WHEN new.v = 'slow' BEGIN SELECT {SLOW}; END;"
        ))
        .await;
        let tab = Tab::new(&pool);
        tab.session.begin(&pool).await.unwrap();
        tab.apply("t", update("1", vec![cell("v", Some("kept?"))])).await.unwrap();
        let session = tab.session.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            session.cancel();
        });
        let error = tab.apply("t", update("2", vec![cell("v", Some("slow"))])).await.unwrap_err();
        assert!(error.starts_with(TX_ENDED_MARKER), "{error}");
        assert!(tab.session.end(true).await.is_err(), "the session let the transaction go");
        assert_eq!(scalar(&pool, "SELECT group_concat(v) FROM t").await, "a,b", "the earlier edit went with it");
        // The tab works on.
        assert_eq!(tab.apply("t", update("1", vec![cell("v", Some("c"))])).await, Ok(1));
    }

    #[tokio::test]
    async fn a_commit_blocked_by_a_reader_fails_and_leaves_nothing_behind() {
        let (_dir, pool) = fixture("CREATE TABLE t (id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 'a');").await;
        let tab = Tab::new(&pool);
        // A reader in rollback-journal mode keeps its shared lock until its transaction ends, so COMMIT can't take the file.
        let mut reader = pool.acquire().await.unwrap();
        sqlx::raw_sql("BEGIN; SELECT * FROM t;").execute(&mut *reader).await.unwrap();
        let error = tab.apply("t", update("1", vec![cell("v", Some("b"))])).await.unwrap_err();
        assert!(error.starts_with(LOCKED_MARKER), "{error}");
        sqlx::raw_sql("COMMIT").execute(&mut *reader).await.unwrap();
        drop(reader);
        // The failed connection wasn't returned mid-transaction: every pooled connection can write.
        for _ in 0..4 {
            assert_eq!(tab.apply("t", update("1", vec![cell("v", Some("c"))])).await, Ok(1));
        }
        assert_eq!(scalar(&pool, "SELECT v FROM t").await, "c");

        // Inside Begin Transaction, the failed COMMIT ends it.
        tab.session.begin(&pool).await.unwrap();
        tab.apply("t", update("1", vec![cell("v", Some("d"))])).await.unwrap();
        let mut reader = pool.acquire().await.unwrap();
        sqlx::raw_sql("BEGIN; SELECT * FROM t;").execute(&mut *reader).await.unwrap();
        let error = tab.session.end(true).await.unwrap_err();
        assert!(error.starts_with(TX_ENDED_MARKER) && error.contains("locked"), "{error}");
        sqlx::raw_sql("COMMIT").execute(&mut *reader).await.unwrap();
        drop(reader);
        assert_eq!(scalar(&pool, "SELECT v FROM t").await, "c");
        tab.session.begin(&pool).await.unwrap();
        tab.session.end(false).await.unwrap();
    }

    #[tokio::test]
    async fn an_attached_database_is_read_and_edited_as_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (main, other) = (dir.path().join("main.db"), dir.path().join("other.db"));
        make_db(&main, "CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('main');").await;
        make_db(&other, "CREATE TABLE t (v TEXT, extra INTEGER); INSERT INTO t VALUES ('o1', 1), ('o2', 2);").await;
        let mut config = sample_sqlite("s", &main.to_string_lossy());
        config.attached = vec![crate::connections::model::AttachedDatabase { alias: "other".into(), path: other.to_string_lossy().into() }];
        let pool = pool(&config);
        let session = SqliteSession::new("s");
        let page = fetch_page(&mut session.lease(&pool).await.unwrap(), "other", "t", &DataSpec::default(), 0, 100).await.unwrap();
        assert_eq!(page.source.columns.len(), 2, "the attached table's columns, not main's");
        assert_eq!(page.row_ids, Some(vec!["1".into(), "2".into()]));
        assert_eq!(count_rows(&mut session.lease(&pool).await.unwrap(), "other", "t", &DataSpec::default()).await, Ok(Some(2)));
        let edited = apply_edits(&mut session.lease(&pool).await.unwrap(), "other", "t", &update("2", vec![cell("v", Some("o3"))])).await;
        assert_eq!(edited, Ok(1));
        assert_eq!(scalar(&pool, "SELECT group_concat(v) FROM other.t").await, "o1,o3");
        assert_eq!(scalar(&pool, "SELECT group_concat(v) FROM main.t").await, "main");
    }

    #[tokio::test]
    async fn a_primary_key_that_may_hold_null_is_found_by_rowid() {
        let (_dir, pool) = fixture(
            "CREATE TABLE k (code TEXT PRIMARY KEY, v);
             INSERT INTO k VALUES (NULL, 'a'), (NULL, 'b'), ('x', 'c');
             CREATE TABLE strict_key (code TEXT NOT NULL PRIMARY KEY, v);",
        )
        .await;
        let tab = Tab::new(&pool);
        let page = tab.page("k", &DataSpec::default()).await.unwrap();
        assert_eq!((page.source.primary_key.clone(), page.source.row_id.as_deref()), (vec!["code".to_string()], Some("rowid")));
        assert_eq!(page.row_ids.as_deref().map(<[String]>::len), Some(3), "two NULL keys are still two rows");
        assert_eq!(tab.apply("k", update("2", vec![cell("v", Some("B"))])).await, Ok(1));
        assert_eq!(scalar(&pool, "SELECT group_concat(v) FROM k").await, "a,B,c");
        let page = tab.page("strict_key", &DataSpec::default()).await.unwrap();
        assert_eq!(page.source.row_id, None, "NOT NULL keys are keys");
    }
}
