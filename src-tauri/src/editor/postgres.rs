//! PostgreSQL side of the data editor: a table's columns and primary key, a
//! filtered and sorted page of its rows as text, its row count, and running
//! the statements for a batch of edits. The SQL itself comes from
//! [`super::sql`]; each value is cast to its column's catalog type.

use sqlx::{PgConnection, Row};

use super::model::{DataColumn, DataPage, DataSource, DataSpec, EditBatch};
use super::session_postgres::{CANCELLED, Lease, err};
use super::sql::{build_statements, count_sql, filtered, select_page_sql};
use crate::sql::{Dialect, qualified};

/// Row count queries give up after this long; the pager then shows no total.
const COUNT_TIMEOUT: &str = "5s";

/// Filtered pages give up after this long. Unfiltered ones have no limit, so
/// Last works on a large table.
const PAGE_TIMEOUT: &str = if cfg!(test) { "2s" } else { "60s" };

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// Columns of the columns query: name, type, nullable, has default, read-only
/// reason, comparable, type without its modifier, text-like.
type ColumnRow = (String, String, bool, bool, Option<String>, bool, String, bool);

/// Loads the table's columns and primary key. Needs PostgreSQL 12+ (`attgenerated`).
pub async fn load_source(conn: &mut PgConnection, schema: &str, table: &str) -> Result<DataSource, String> {
    let name = qualified(schema, table);
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_class WHERE oid = to_regclass($1) AND relkind IN ('r', 'p'))",
    )
    .bind(&name)
    .fetch_one(&mut *conn)
    .await
    .map_err(err)?;
    if !exists {
        return Err(format!("Table {name} no longer exists."));
    }
    let columns: Vec<ColumnRow> = sqlx::query_as(
        "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull,
                a.atthasdef OR a.attidentity <> '',
                CASE WHEN a.attgenerated <> '' THEN 'Generated column'
                     WHEN a.attidentity = 'a' THEN 'Identity column (GENERATED ALWAYS)'
                     WHEN a.atttypid = 'bytea'::regtype THEN 'Binary data'
                END,
                -- A default btree operator class, as sorting looks one up: for
                -- the type under any domains, a type it is implicitly binary
                -- coercible to (varchar to text), or its polymorphic family.
                EXISTS (
                  SELECT FROM pg_opclass o
                  JOIN pg_am m ON m.oid = o.opcmethod
                  JOIN pg_type i ON i.oid = o.opcintype
                  WHERE m.amname = 'btree' AND o.opcdefault
                    AND (i.oid = b.oid
                         OR i.typname = CASE WHEN b.typcategory = 'A' THEN 'anyarray'
                                             WHEN b.typtype = 'e' THEN 'anyenum'
                                             WHEN b.typtype = 'r' THEN 'anyrange'
                                             WHEN b.typtype = 'm' THEN 'anymultirange'
                                             WHEN b.typtype = 'c' THEN 'record'
                                        END
                         OR EXISTS (SELECT FROM pg_cast c
                                    WHERE c.castsource = b.oid AND c.casttarget = i.oid
                                      AND c.castmethod = 'b' AND c.castcontext = 'i'))),
                -- The base type, as a domain's modifier would cut a value and its
                -- CHECK would reject one. -1, not NULL: with NULL, char(3) comes
                -- back as `character`, which means char(1).
                format_type(b.oid, -1),
                b.typcategory = 'S'
         FROM pg_attribute a
         CROSS JOIN LATERAL (
           WITH RECURSIVE base AS (
             SELECT t.oid, t.typtype, t.typcategory, t.typbasetype FROM pg_type t WHERE t.oid = a.atttypid
             UNION ALL
             SELECT p.oid, p.typtype, p.typcategory, p.typbasetype
             FROM pg_type p JOIN base ON p.oid = base.typbasetype
           )
           SELECT oid, typtype, typcategory FROM base WHERE typbasetype = 0
         ) b
         WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped
         ORDER BY a.attnum",
    )
    .bind(&name)
    .fetch_all(&mut *conn)
    .await
    .map_err(err)?;
    let primary_key: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname::text
         FROM pg_index i
         CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord)
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
         WHERE i.indrelid = to_regclass($1) AND i.indisprimary
         ORDER BY k.ord",
    )
    .bind(&name)
    .fetch_all(&mut *conn)
    .await
    .map_err(err)?;
    let read_only = primary_key
        .is_empty()
        .then(|| "This table has no primary key, so its rows can't be told apart for editing.".to_string());
    let columns = columns
        .into_iter()
        .map(|(name, type_name, nullable, has_default, read_only, comparable, filter_type, text_like)| DataColumn {
            name,
            type_name,
            nullable,
            has_default,
            read_only,
            comparable,
            filter_type,
            text_like,
            untyped: false,
        })
        .collect();
    Ok(DataSource { columns, primary_key, read_only, row_id: None })
}
/// The table's shape and one page of its rows. Runs in a read-only scope that
/// is always rolled back.
pub async fn fetch_page(lease: &mut Lease<'_>, schema: &str, table: &str, spec: &DataSpec, offset: u64, limit: u64) -> Result<DataPage, String> {
    lease.open_read_scope().await?;
    let page = read_page(lease.conn(), schema, table, spec, offset, limit).await;
    let closed = lease.close_scope(false).await;
    let page = page?;
    closed?;
    Ok(page)
}

async fn read_page(conn: &mut PgConnection, schema: &str, table: &str, spec: &DataSpec, offset: u64, limit: u64) -> Result<DataPage, String> {
    let source = load_source(conn, schema, table).await?;
    let (sql, binds) = select_page_sql(Dialect::Postgres, schema, table, &source, spec, offset, limit)?;
    let limited = filtered(spec);
    if limited {
        set_timeout(conn, PAGE_TIMEOUT).await?;
    }
    // Not persistent: nearly every page and filter is a different statement.
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false);
    for value in binds {
        query = query.bind(value);
    }
    let fetched = query.fetch_all(&mut *conn).await.map_err(|e| {
        if limited && is_timeout(&e) {
            format!("The filter took longer than {PAGE_TIMEOUT}, so it was stopped. A narrower filter, or one on an indexed column, may be faster.")
        } else {
            err(e)
        }
    })?;
    let width = source.columns.len();
    let rows = fetched
        .iter()
        .map(|row| (0..width).map(|i| row.try_get::<Option<String>, _>(i).ok().flatten()).collect())
        .collect();
    Ok(DataPage { source, rows, row_ids: None })
}

/// The exact number of rows the spec selects, or `None` if counting takes
/// longer than [`COUNT_TIMEOUT`].
pub async fn count_rows(lease: &mut Lease<'_>, schema: &str, table: &str, spec: &DataSpec) -> Result<Option<i64>, String> {
    lease.open_read_scope().await?;
    let count = count_with_timeout(lease.conn(), schema, table, spec).await;
    let closed = lease.close_scope(false).await;
    let count = count?;
    closed?;
    Ok(count)
}

/// Counts inside the caller's scope; its rollback ends the `SET LOCAL`.
async fn count_with_timeout(conn: &mut PgConnection, schema: &str, table: &str, spec: &DataSpec) -> Result<Option<i64>, String> {
    let source = load_source(conn, schema, table).await?;
    let (sql, binds) = count_sql(Dialect::Postgres, schema, table, &source, spec)?;
    set_timeout(conn, COUNT_TIMEOUT).await?;
    let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).persistent(false);
    for value in binds {
        query = query.bind(value);
    }
    match query.fetch_one(conn).await {
        Ok(n) => Ok(Some(n)),
        Err(e) if is_timeout(&e) => Ok(None),
        Err(e) => Err(err(e)),
    }
}

/// Limits the rest of the scope's statements; the scope's rollback ends it.
async fn set_timeout(conn: &mut PgConnection, timeout: &str) -> Result<(), String> {
    let sql = format!("SET LOCAL statement_timeout = '{timeout}'");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(conn).await.map(drop).map_err(err)
}

fn is_timeout(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|db| db.code().as_deref() == Some("57014") && db.message().contains("statement timeout"))
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Applies a batch of edits all or nothing: in its own transaction, or inside
/// the user's transaction in a savepoint (so a failure leaves it usable).
/// Returns the number of rows changed.
pub async fn apply_edits(lease: &mut Lease<'_>, schema: &str, table: &str, batch: &EditBatch) -> Result<u64, String> {
    lease.open_scope().await?;
    let applied = run_batch(lease.conn(), schema, table, batch).await;
    let closed = lease.close_scope(applied.is_ok()).await;
    let applied = applied?;
    closed?;
    Ok(applied)
}

async fn run_batch(conn: &mut PgConnection, schema: &str, table: &str, batch: &EditBatch) -> Result<u64, String> {
    // Checked against the table as this connection sees it now.
    let source = load_source(conn, schema, table).await?;
    let mut changed = 0;
    for statement in build_statements(Dialect::Postgres, schema, table, &source, batch)? {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(statement.sql.clone()));
        for value in &statement.binds {
            query = query.bind(value.clone());
        }
        let failed = |message: String| format!("{message}\n\nFailed statement:\n{}", statement.sql);
        let rows = match query.execute(&mut *conn).await {
            Ok(done) => done.rows_affected(),
            // Stop's error stays exactly CANCELLED, so the UI shows it as a notice.
            Err(e) => {
                let message = err(e);
                return Err(if message == CANCELLED { message } else { failed(message) });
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
    use super::*;
    use crate::editor::model::{FilterNode, FilterOp, GroupOp, RowUpdate, SortKey};
    use crate::editor::sql::tests::{cell, condition, custom, group, list, negated};

    /// Needs a live server; see `connections::postgres::tests::connects_to_live_server`.
    #[tokio::test]
    #[ignore]
    async fn edits_data_on_live_server() {
        use crate::editor::session_postgres::{CANCELLED, HeldSession};
        use std::sync::Arc;

        let port: u16 = std::env::var("HUXDB_TEST_PG_PORT").unwrap().parse().unwrap();
        let config = crate::connections::model::ConnectionConfig {
            id: "live".into(),
            port,
            ..crate::connections::model::sample("live")
        };
        let pool = crate::connections::postgres::pool(&config, "postgres");
        let schema = "huxdb_data_test";
        sqlx::raw_sql(
            "DROP SCHEMA IF EXISTS huxdb_data_test CASCADE;
             CREATE SCHEMA huxdb_data_test;
             CREATE TYPE huxdb_data_test.mood AS ENUM ('sad', 'happy');
             CREATE TABLE huxdb_data_test.items (
               id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
               name text NOT NULL DEFAULT 'unnamed',
               price numeric(10,2), at timestamptz, doc jsonb, uid uuid, ok bool, tags int[],
               mood huxdb_data_test.mood, raw bytea,
               doubled numeric GENERATED ALWAYS AS (price * 2) STORED);
             INSERT INTO huxdb_data_test.items (name, price) SELECT 'item ' || g, g FROM generate_series(1, 25) g;
             CREATE TABLE huxdb_data_test.keyless (a int);",
        )
        .execute(&pool)
        .await
        .unwrap();
        let session = Arc::new(HeldSession::new("live"));
        let page = |offset| {
            let (session, pool) = (session.clone(), pool.clone());
            async move { fetch_page(&mut session.lease(&pool).await.unwrap(), schema, "items", &DataSpec::default(), offset, 10).await }
        };
        let apply = |batch: EditBatch| {
            let (session, pool) = (session.clone(), pool.clone());
            async move { apply_edits(&mut session.lease(&pool).await.unwrap(), schema, "items", &batch).await }
        };
        let name_of = |id: i32| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT name FROM huxdb_data_test.items WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&pool)
                    .await
                    .unwrap()
            }
        };
        let update = |id: &str, values| EditBatch {
            updates: vec![RowUpdate { key: vec![id.into()], values }],
            ..Default::default()
        };

        // Shape and paging.
        let first = page(10).await.unwrap();
        assert_eq!(first.source.primary_key, ["id"]);
        let read_only: Vec<_> = first.source.columns.iter().filter(|c| c.read_only.is_some()).map(|c| c.name.as_str()).collect();
        assert_eq!(read_only, ["raw", "doubled"]);
        assert_eq!(first.rows.len(), 10);
        assert_eq!(first.rows[0][..3], [Some("11".into()), Some("item 11".into()), Some("11.00".into())]);
        assert_eq!(count_rows(&mut session.lease(&pool).await.unwrap(), schema, "items", &DataSpec::default()).await, Ok(Some(25)));
        let keyless = fetch_page(&mut session.lease(&pool).await.unwrap(), schema, "keyless", &DataSpec::default(), 0, 10).await.unwrap();
        assert!(keyless.source.read_only.is_some());

        // Every kind of value goes in as text and is cast by the server.
        let typed = vec![
            cell("price", Some("12.5")),
            cell("at", Some("2024-01-02 03:04:05+00")),
            cell("doc", Some(r#"{"a": [1, 2]}"#)),
            cell("uid", Some("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")),
            cell("ok", Some("true")),
            cell("tags", Some("{1,2,3}")),
            cell("mood", Some("happy")),
            cell("name", Some("")),
        ];
        assert_eq!(apply(update("1", typed)).await, Ok(1));
        let row = &page(0).await.unwrap().rows[0];
        assert_eq!(row[1].as_deref(), Some(""), "an empty string stays an empty string");
        assert_eq!(row[2].as_deref(), Some("12.50"));
        assert_eq!(row[7].as_deref(), Some("{1,2,3}"));
        assert_eq!(row[10].as_deref(), Some("25.00"), "the generated column follows");

        // Inserts take defaults; deletes and updates must hit exactly one row.
        let inserted = EditBatch { inserts: vec![vec![], vec![cell("name", Some("named")), cell("price", None)]], ..Default::default() };
        assert_eq!(apply(inserted).await, Ok(2));
        assert_eq!(name_of(26).await.as_deref(), Some("unnamed"));
        let gone = apply(EditBatch { deletes: vec![vec!["999".into()]], ..Default::default() }).await.unwrap_err();
        assert!(gone.contains("0 rows matched"), "{gone}");
        let bad = apply(EditBatch {
            deletes: vec![vec!["2".into()]],
            updates: vec![RowUpdate { key: vec!["3".into()], values: vec![cell("price", Some("abc"))] }],
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(bad.contains("invalid input syntax") && bad.contains("Failed statement"), "{bad}");
        assert_eq!(name_of(2).await.as_deref(), Some("item 2"), "a failed batch changes nothing");

        // Inside a transaction: edits are visible to the tab only, a failed
        // batch leaves the transaction usable, and rollback undoes it all.
        session.begin(&pool).await.unwrap();
        assert!(session.begin(&pool).await.is_err());
        assert_eq!(apply(update("4", vec![cell("name", Some("in tx"))])).await, Ok(1));
        assert!(apply(update("4", vec![cell("price", Some("abc"))])).await.is_err());
        assert_eq!(page(0).await.unwrap().rows[3][1].as_deref(), Some("in tx"));
        assert_eq!(name_of(4).await.as_deref(), Some("item 4"), "other connections don't see it yet");
        session.end(false).await.unwrap();
        assert_eq!(name_of(4).await.as_deref(), Some("item 4"));
        assert!(session.end(false).await.is_err());

        session.begin(&pool).await.unwrap();
        assert_eq!(apply(EditBatch { deletes: vec![vec!["5".into()]], ..Default::default() }).await, Ok(1));
        session.end(true).await.unwrap();
        assert_eq!(name_of(5).await, None);

        // Stop cancels the running statement; an open transaction survives it.
        session.begin(&pool).await.unwrap();
        apply(update("6", vec![cell("name", Some("kept"))])).await.unwrap();
        let sleeper = {
            let (session, pool) = (session.clone(), pool.clone());
            tokio::spawn(async move {
                let mut lease = session.lease(&pool).await.unwrap();
                lease.open_scope().await.unwrap();
                let slept = sqlx::raw_sql("SELECT pg_sleep(10)").execute(lease.conn()).await.map_err(err);
                lease.close_scope(false).await.unwrap();
                slept.map(drop)
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        session.cancel(&pool).await.unwrap();
        assert_eq!(sleeper.await.unwrap(), Err(CANCELLED.to_string()));
        session.end(true).await.unwrap();
        assert_eq!(name_of(6).await.as_deref(), Some("kept"));

        // Stop on a Commit waiting for a row lock reports exactly CANCELLED.
        let mut blocker = pool.begin().await.unwrap();
        sqlx::raw_sql("UPDATE huxdb_data_test.items SET name = 'locked' WHERE id = 7").execute(&mut *blocker).await.unwrap();
        let waiting = tokio::spawn(apply(update("7", vec![cell("name", Some("waits"))])));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        session.cancel(&pool).await.unwrap();
        assert_eq!(waiting.await.unwrap(), Err(CANCELLED.to_string()));
        blocker.rollback().await.unwrap();
        assert_eq!(name_of(7).await.as_deref(), Some("item 7"));

        sqlx::raw_sql("DROP SCHEMA huxdb_data_test CASCADE").execute(&pool).await.unwrap();
    }

    /// Needs a live server; see `connections::postgres::tests::connects_to_live_server`.
    #[tokio::test]
    #[ignore]
    async fn filters_and_sorts_on_live_server() {
        use crate::editor::session_postgres::{CANCELLED, HeldSession};
        use std::collections::{HashMap, HashSet};
        use std::sync::Arc;

        let port: u16 = std::env::var("HUXDB_TEST_PG_PORT").unwrap().parse().unwrap();
        let config = crate::connections::model::ConnectionConfig {
            id: "live-filter".into(),
            port,
            ..crate::connections::model::sample("live-filter")
        };
        let pool = crate::connections::postgres::pool(&config, "postgres");
        let schema = "huxdb_filter_test";
        sqlx::raw_sql(
            "DROP SCHEMA IF EXISTS huxdb_filter_test CASCADE;
             CREATE SCHEMA huxdb_filter_test;
             SET search_path = huxdb_filter_test;
             CREATE TYPE mood AS ENUM ('sad', 'happy');
             CREATE DOMAIN small AS int;
             CREATE DOMAIN smaller AS small;
             CREATE TABLE t (
               id int PRIMARY KEY, age int, grp text, label varchar(10), amount numeric(10,2),
               at timestamptz, uid uuid, mood mood, doc json, bin jsonb, x xml, pt point,
               dom smaller, arr int[], rng int4range, raw bytea, jarr json[]);
             INSERT INTO t (id, age, grp, label, amount, at, uid, mood, doc, bin)
             SELECT g, 26 - g, 'g' || g % 3, 'l' || g, CASE WHEN g % 5 <> 0 THEN g * 1.5 END,
                    '2024-01-01 00:00:00+00'::timestamptz + g * interval '1 day',
                    md5(g::text)::uuid, (ARRAY['sad', 'happy'])[g % 2 + 1]::mood, '{}', '{}'
             FROM generate_series(1, 25) g;
             CREATE FUNCTION touch() RETURNS bool LANGUAGE plpgsql AS
               $$ BEGIN UPDATE huxdb_filter_test.t SET age = 0; RETURN true; END $$;
             CREATE TABLE parts (a int, b int) PARTITION BY RANGE (a);
             CREATE TABLE parts_low PARTITION OF parts FOR VALUES FROM (0) TO (100);
             CREATE TABLE parts_high PARTITION OF parts FOR VALUES FROM (100) TO (200);
             INSERT INTO parts SELECT g, g % 2 FROM generate_series(50, 149) g;
             RESET search_path;",
        )
        .execute(&pool)
        .await
        .unwrap();
        let session = Arc::new(HeldSession::new("live-filter"));
        let page = |spec: DataSpec, offset, limit| {
            let (session, pool) = (session.clone(), pool.clone());
            async move { fetch_page(&mut session.lease(&pool).await.unwrap(), schema, "t", &spec, offset, limit).await }
        };
        let count = |spec: DataSpec| {
            let (session, pool) = (session.clone(), pool.clone());
            async move { count_rows(&mut session.lease(&pool).await.unwrap(), schema, "t", &spec).await }
        };
        let typed_where = |text: &str| DataSpec { where_sql: Some(text.into()), ..Default::default() };
        let typed_order = |text: &str| DataSpec { order_sql: Some(text.into()), ..Default::default() };
        let filter = |column: &str, op, value: Option<&str>| DataSpec { filter: Some(condition(column, op, value)), ..Default::default() };
        let column = |name: &str| ["id", "age", "grp", "label", "amount", "at", "uid", "mood"].iter().position(|c| *c == name).unwrap();
        let ids = |page: &DataPage| page.rows.iter().map(|r| r[0].clone().unwrap()).collect::<Vec<_>>();
        let original_ages = || {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM huxdb_filter_test.t WHERE age > 0").fetch_one(&pool).await.unwrap()
            }
        };

        let count_where = |text: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM huxdb_filter_test.t WHERE {text}")))
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };

        // Which types sort follows the catalog, through domains and coercions.
        let source = page(DataSpec::default(), 0, 1).await.unwrap().source;
        let comparable: HashMap<_, _> = source.columns.iter().map(|c| (c.name.as_str(), c.comparable)).collect();
        for name in ["id", "grp", "label", "amount", "at", "uid", "mood", "bin", "dom", "arr", "rng", "raw"] {
            assert!(comparable[name], "{name} is comparable");
        }
        for name in ["doc", "x", "pt"] {
            assert!(!comparable[name], "{name} isn't comparable");
        }

        // Typed sorts see the real types, by name and by position: 9 before 10.
        let by_age = page(typed_order("age"), 0, 25).await.unwrap();
        assert_eq!(by_age.rows[0][column("age")].as_deref(), Some("1"));
        assert_eq!(by_age.rows[9][column("age")].as_deref(), Some("10"));
        let by_position = page(typed_order("2 DESC"), 0, 25).await.unwrap();
        assert_eq!(by_position.rows[0][column("age")].as_deref(), Some("25"));
        // And so do header sorts.
        let header = |name: &str, descending| DataSpec { sort: vec![SortKey { column: name.into(), descending }], ..Default::default() };
        assert_eq!(page(header("age", true), 0, 1).await.unwrap().rows[0][column("age")].as_deref(), Some("25"));
        assert_eq!(page(header("amount", false), 16, 1).await.unwrap().rows[0][column("amount")].as_deref(), Some("31.50"));

        // Paging through a non-unique sort neither repeats nor skips rows.
        let mut seen = Vec::new();
        for offset in (0..25).step_by(7) {
            seen.extend(ids(&page(header("grp", false), offset, 7).await.unwrap()));
        }
        assert_eq!(seen.len(), 25);
        assert_eq!(seen.iter().collect::<HashSet<_>>().len(), 25);

        // A keyless partitioned table too: ctid repeats across its partitions.
        let mut seen = Vec::new();
        for offset in (0..100).step_by(30) {
            let spec = header("b", false);
            let rows = fetch_page(&mut session.lease(&pool).await.unwrap(), schema, "parts", &spec, offset, 30).await.unwrap();
            seen.extend(ids(&rows));
        }
        assert_eq!(seen.iter().collect::<HashSet<_>>().len(), 100);

        // Filter by Value on each kind of value, as the grid shows it.
        let row = page(typed_where("id = 7"), 0, 1).await.unwrap().rows[0].clone();
        for name in ["id", "age", "grp", "label", "amount", "at", "uid", "mood"] {
            let i = column(name);
            let value = row[i].as_deref();
            let equal = page(filter(name, FilterOp::Eq, value), 0, 25).await.unwrap();
            assert!(equal.rows.iter().any(|r| r[0].as_deref() == Some("7")), "{name} = {value:?}");
            assert!(equal.rows.iter().all(|r| r[i].as_deref() == value), "{name}");
            let other = page(filter(name, FilterOp::Ne, value), 0, 25).await.unwrap();
            assert!(!other.rows.is_empty() && other.rows.iter().all(|r| r[i].as_deref() != value), "{name}");
        }
        assert_eq!(count(filter("amount", FilterOp::IsNull, None)).await, Ok(Some(5)));
        assert_eq!(count(filter("doc", FilterOp::IsNotNull, None)).await, Ok(Some(25)));

        // The count follows both kinds of filter together.
        let both = DataSpec { where_sql: Some("id <= 10".into()), ..filter("grp", FilterOp::Eq, Some("g1")) };
        assert_eq!(count(both.clone()).await, Ok(Some(4)));
        assert_eq!(page(both, 0, 25).await.unwrap().rows.len(), 4);

        // Typed text can't remove the generated LIMIT or the unique order.
        assert_eq!(page(typed_where("1=1 --"), 0, 10).await.unwrap().rows.len(), 10);
        let commented = page(typed_order("grp --"), 0, 25).await.unwrap();
        assert_eq!(ids(&commented), ids(&page(header("grp", false), 0, 25).await.unwrap()));
        assert_eq!(commented.rows.len(), 25);
        assert!(page(typed_order("grp LIMIT 1 --"), 0, 10).await.is_err());
        assert!(page(typed_where("true) --"), 0, 10).await.is_err());
        assert!(page(typed_where("true) LIMIT 1 --"), 0, 10).await.is_err());
        assert!(page(typed_where("/* open"), 0, 10).await.is_err());

        // One statement only, and no writes.
        let two = "true); DELETE FROM huxdb_filter_test.t; SELECT (true";
        assert!(page(typed_where(two), 0, 10).await.is_err());
        assert!(count(typed_where(two)).await.is_err());
        let write = "huxdb_filter_test.touch()";
        let bypass = "set_config('transaction_read_only', 'off', true) = 'off'";
        let refused = page(typed_where(write), 0, 10).await.unwrap_err();
        assert!(refused.contains("read-only transaction"), "{refused}");
        assert!(count(typed_where(write)).await.unwrap_err().contains("read-only transaction"));
        assert!(page(typed_where(bypass), 0, 10).await.is_err());
        assert!(page(typed_order("huxdb_filter_test.touch()"), 0, 10).await.is_err());
        assert!(page(typed_order("id FOR UPDATE OF t"), 0, 10).await.is_err());
        assert_eq!(original_ages().await, 25);

        // The same inside a transaction, which stays usable and read-write.
        session.begin(&pool).await.unwrap();
        let edit = EditBatch {
            updates: vec![RowUpdate { key: vec!["1".into()], values: vec![cell("grp", Some("first"))] }],
            ..Default::default()
        };
        let apply = |batch: EditBatch| {
            let (session, pool) = (session.clone(), pool.clone());
            async move { apply_edits(&mut session.lease(&pool).await.unwrap(), schema, "t", &batch).await }
        };
        assert_eq!(apply(edit.clone()).await, Ok(1));
        let refused = page(typed_where(write), 0, 10).await.unwrap_err();
        assert!(refused.contains("read-only transaction"), "{refused}");
        assert!(page(typed_where(bypass), 0, 10).await.is_err());
        assert!(page(typed_where(two), 0, 10).await.is_err());
        let held = session.lease(&pool).await;
        let read_only: String = {
            let mut lease = held.unwrap();
            sqlx::query_scalar("SELECT current_setting('transaction_read_only')").fetch_one(lease.conn()).await.unwrap()
        };
        assert_eq!(read_only, "off", "the transaction is read-write again");
        assert_eq!(count(filter("grp", FilterOp::Eq, Some("first"))).await, Ok(Some(1)), "sees its own edit");
        let second = EditBatch {
            updates: vec![RowUpdate { key: vec!["2".into()], values: vec![cell("grp", Some("second"))] }],
            ..Default::default()
        };
        assert_eq!(apply(second).await, Ok(1));
        session.end(true).await.unwrap();
        assert_eq!(count(typed_where("grp IN ('first', 'second')")).await, Ok(Some(2)), "the writes committed");
        assert_eq!(original_ages().await, 25);

        // The builder's operators, on the values the server really holds.
        let spec_of = |node: FilterNode| DataSpec { filter: Some(node), ..Default::default() };
        let matches = |node: FilterNode| count(spec_of(node));
        assert_eq!(matches(condition("age", FilterOp::Contains, Some("5"))).await, Ok(Some(3)), "5, 15, 25");
        assert_eq!(matches(condition("mood", FilterOp::Contains, Some("APP"))).await, Ok(Some(count_where("mood = 'happy'").await)), "any case, on an enum");
        assert_eq!(matches(condition("doc", FilterOp::Contains, Some("{"))).await, Ok(Some(25)), "on json, which can't be compared");
        assert_eq!(matches(condition("grp", FilterOp::BeginsWith, Some("g"))).await, Ok(Some(23)), "two were edited above");
        assert_eq!(matches(condition("label", FilterOp::EndsWith, Some("5"))).await, Ok(Some(3)));
        assert_eq!(matches(condition("age", FilterOp::Gt, Some("20"))).await, Ok(Some(5)));
        assert_eq!(matches(condition("age", FilterOp::Le, Some("20"))).await, Ok(Some(20)));
        assert_eq!(matches(list("age", FilterOp::Between, &["3", "5"])).await, Ok(Some(3)));
        assert_eq!(matches(list("age", FilterOp::In, &["1", "", "2", "99"])).await, Ok(Some(2)));
        assert_eq!(matches(negated(list("age", FilterOp::In, &["1", "2"]))).await, Ok(Some(23)));
        assert_eq!(matches(custom("age % 2 = 0")).await, Ok(Some(12)));
        assert!(matches(condition("age", FilterOp::Gt, Some("abc"))).await.unwrap_err().contains("invalid input syntax"));
        // (age <= 2 OR (age > 20 AND NOT age = 25))
        let nested = group(
            GroupOp::Or,
            vec![
                condition("age", FilterOp::Le, Some("2")),
                group(GroupOp::And, vec![condition("age", FilterOp::Gt, Some("20")), negated(condition("age", FilterOp::Eq, Some("25")))]),
            ],
        );
        assert_eq!(matches(nested.clone()).await, Ok(Some(6)));
        assert_eq!(page(spec_of(nested), 0, 25).await.unwrap().rows.len(), 6);
        // NOT keeps NULL rows out, like <>: 20 of the 25 have an amount.
        assert_eq!(matches(negated(condition("amount", FilterOp::Gt, Some("0")))).await, Ok(Some(0)));
        // Custom text is as guarded as the typed WHERE.
        assert!(matches(custom(write)).await.unwrap_err().contains("read-only transaction"));
        assert_eq!(page(spec_of(group(GroupOp::And, vec![custom("true --")])), 0, 10).await.unwrap().rows.len(), 10);
        assert_eq!(original_ages().await, 25);

        // LIKE's wildcards in a value are literal, and each type's value keeps
        // its precision: a cast to the column's own type would round or cut it.
        let values = "
             CREATE TABLE huxdb_filter_test.vals (
               id int PRIMARY KEY, txt text, n numeric(10,2), v varchar(3), c char(3), b bit(3),
               ts timestamp(0), d huxdb_filter_test.dv, e text, p huxdb_filter_test.pos);
             INSERT INTO huxdb_filter_test.vals VALUES
               (1, '50% off', 1.01, 'abc', 'abc', B'101', '2024-01-01 00:00:01', '', '', 1),
               (2, '50 off', 2.00, 'abd', 'x', B'111', '2024-01-01 00:00:02', 'abcde', 'y', 2),
               (3, 'a_b', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
               (4, 'axb', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
               (5, 'c\\d', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);";
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DOMAIN huxdb_filter_test.dv AS varchar(5); CREATE DOMAIN huxdb_filter_test.pos AS int CHECK (VALUE > 0); {values}"))).execute(&pool).await.unwrap();
        let vals = |node: FilterNode| {
            let (session, pool) = (session.clone(), pool.clone());
            async move { count_rows(&mut session.lease(&pool).await.unwrap(), schema, "vals", &DataSpec { filter: Some(node), ..Default::default() }).await }
        };
        assert_eq!(vals(condition("txt", FilterOp::Contains, Some("0%"))).await, Ok(Some(1)));
        assert_eq!(vals(condition("txt", FilterOp::Contains, Some("a_b"))).await, Ok(Some(1)));
        assert_eq!(vals(condition("txt", FilterOp::Contains, Some("c\\d"))).await, Ok(Some(1)));
        assert_eq!(vals(condition("n", FilterOp::Gt, Some("1.005"))).await, Ok(Some(2)), "1.005 isn't rounded up to 1.01");
        assert_eq!(vals(condition("n", FilterOp::Eq, Some("1.005"))).await, Ok(Some(0)));
        assert_eq!(vals(condition("v", FilterOp::Eq, Some("abcd"))).await, Ok(Some(0)), "abcd isn't cut to abc");
        assert_eq!(vals(condition("c", FilterOp::Eq, Some("abcd"))).await, Ok(Some(0)));
        assert_eq!(vals(condition("c", FilterOp::Eq, Some("abc"))).await, Ok(Some(1)), "a char(3) isn't cut to one character");
        assert_eq!(vals(condition("c", FilterOp::Eq, Some("x"))).await, Ok(Some(1)), "padding doesn't count");
        assert_eq!(vals(condition("b", FilterOp::Eq, Some("101"))).await, Ok(Some(1)), "a bit(3) isn't cut to one bit");
        assert_eq!(vals(condition("ts", FilterOp::Gt, Some("2024-01-01 00:00:01.4"))).await, Ok(Some(1)), "fractions aren't rounded away");
        assert_eq!(vals(condition("d", FilterOp::Eq, Some("abcdefg"))).await, Ok(Some(0)), "a domain's modifier doesn't cut it either");
        assert_eq!(vals(condition("p", FilterOp::Gt, Some("-1"))).await, Ok(Some(2)), "a domain's CHECK is about stored values");
        assert_eq!(vals(condition("e", FilterOp::IsEmpty, None)).await, Ok(Some(1)));
        assert_eq!(vals(condition("d", FilterOp::IsEmpty, None)).await, Ok(Some(1)), "a text domain can be empty");
        assert!(vals(condition("n", FilterOp::IsEmpty, None)).await.unwrap_err().contains("isn't text"));

        // A slow filter times out inside a transaction, which stays usable,
        // with its timeout back as it was. An unfiltered page has no limit.
        session.begin(&pool).await.unwrap();
        assert_eq!(apply(EditBatch { deletes: vec![vec!["25".into()]], ..Default::default() }).await, Ok(1));
        let slow = page(typed_where("pg_sleep(1) IS NOT NULL"), 0, 25).await.unwrap_err();
        assert!(slow.contains("took longer than"), "{slow}");
        assert_eq!(count(filter("id", FilterOp::Eq, Some("25"))).await, Ok(Some(0)), "still sees its own delete");
        let setting: String = {
            let mut lease = session.lease(&pool).await.unwrap();
            sqlx::query_scalar("SELECT current_setting('statement_timeout')").fetch_one(lease.conn()).await.unwrap()
        };
        assert_eq!(setting, "0");
        session.end(false).await.unwrap();
        assert_eq!(count(DataSpec::default()).await, Ok(Some(25)));

        // A server-side timeout on an unfiltered page isn't called the filter's.
        session.begin(&pool).await.unwrap();
        {
            let mut lease = session.lease(&pool).await.unwrap();
            sqlx::raw_sql("SET LOCAL statement_timeout = '100ms'").execute(lease.conn()).await.unwrap();
        }
        let slow = page(typed_order("pg_sleep(0.5)::text"), 0, 25).await.unwrap_err();
        assert!(slow.contains("statement timeout") && !slow.contains("filter"), "{slow}");
        session.end(false).await.unwrap();

        // Counting gives up without an error; Stop cancels a slow page.
        assert_eq!(count(typed_where("pg_sleep(6) IS NOT NULL")).await, Ok(None));
        let slow = tokio::spawn(page(typed_where("pg_sleep(10) IS NOT NULL"), 0, 10));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        session.cancel(&pool).await.unwrap();
        assert_eq!(slow.await.unwrap(), Err(CANCELLED.to_string()));

        sqlx::raw_sql("DROP SCHEMA huxdb_filter_test CASCADE").execute(&pool).await.unwrap();
    }
}

