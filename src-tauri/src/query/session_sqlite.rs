//! A SQLite query tab's session: its own connection, opened like the pool's
//! (attachments, `busy_timeout`, foreign keys), because `PRAGMA` settings,
//! temp tables and a typed `ATTACH` belong to a connection. It opens on the
//! first Run and closes with the tab.
//!
//! As on PostgreSQL, user SQL runs as typed, a statement at a time, and every
//! stream is read to its end. Unlike it:
//! - The transaction state is read from the connection after each statement
//!   (`sqlite3_get_autocommit`). SQLite has no failed state: an error leaves a
//!   transaction open, unless it rolled the transaction back, which this sees.
//! - Stop is a progress handler, installed when the connection opens. It
//!   interrupts a statement, which inside a transaction rolls back the whole
//!   transaction if the statement was writing. It doesn't cut short a wait for
//!   another connection's lock; that ends at `busy_timeout`.
//! - There are no notices, and a connection to a local file isn't lost the way
//!   a server connection is, so there is no reconnect.

use std::ffi::{CStr, c_char, c_int};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use libsqlite3_sys as ffi;
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, Column, Connection, Decode, Either, Row, Sqlite, SqliteConnection, TypeInfo, ValueRef};

use super::model::{QueryError, QueryEvent, ResultSet, StatementOutcome, TextRange};
use super::scanner::{self, Info, Offsets, Scope, TxEffect, TxState};
use super::session_postgres::MAX_ROWS;
use crate::connections::model::ConnectionConfig;
use crate::sql::Dialect;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// `SQLITE_INTERRUPT`, what the progress handler's stop gives.
const INTERRUPTED: i32 = 9;

/// The connection a tab's statements run on.
struct Live {
    conn: SqliteConnection,
    tx: TxState,
}

/// What a Run needs to know.
pub struct RunRequest<'a> {
    pub run_id: u64,
    pub config: &'a ConnectionConfig,
    pub sql: &'a str,
    pub scope: Scope,
    pub continue_on_error: bool,
}

/// One tab's session. Runs on it go one at a time.
pub struct QuerySession {
    pub connection_id: String,
    live: tokio::sync::Mutex<Option<Live>>,
    /// The Run in progress, for Stop.
    running: Mutex<Option<u64>>,
    /// Stop, read by the progress handler and between statements.
    stop: Arc<AtomicBool>,
    /// The statement passed a row limit and is a plain read outside a
    /// transaction, so it can be interrupted without losing anything.
    limit: Arc<AtomicBool>,
    /// The tab closed.
    closed: AtomicBool,
}

/// SQLite's message for a failure, and where in the statement it points.
fn database_error(e: &sqlx::Error) -> Option<(QueryError, i32)> {
    let db = e.as_database_error()?;
    let code = db.code().and_then(|c| c.parse::<i32>().ok()).unwrap_or(0);
    // SQLITE_BUSY and SQLITE_LOCKED: SQLite allows one writer per file.
    let hint = matches!(code & 0xff, 5 | 6).then(|| {
        "Another tab or program holds a write transaction on this file, and it didn't end within 5 seconds.".to_string()
    });
    let error = QueryError { message: db.message().to_string(), code: Some(code.to_string()), detail: None, hint, position: None };
    Some((error, code))
}

/// Locks the raw handle; `None` if the connection is gone.
macro_rules! with_handle {
    ($conn:expr, |$db:ident| $body:expr) => {
        match $conn.lock_handle().await {
            Ok(mut handle) => {
                let $db = handle.as_raw_handle().as_ptr();
                // SAFETY: the handle is locked, so the connection is open and idle.
                Some(unsafe { $body })
            }
            Err(_) => None,
        }
    };
}

/// Whether the connection is outside any transaction; `None` if it's gone.
async fn autocommit(conn: &mut SqliteConnection) -> Option<bool> {
    with_handle!(conn, |db| ffi::sqlite3_get_autocommit(db) != 0)
}

/// The byte offset in the statement that the last error points at, if any.
async fn error_offset(conn: &mut SqliteConnection) -> Option<usize> {
    with_handle!(conn, |db| ffi::sqlite3_error_offset(db)).and_then(|offset| usize::try_from(offset).ok())
}

/// A statement's column names, without running it: for one that returned no
/// rows. Prepared through the raw handle, so nothing is cached.
pub(crate) async fn columns_of(conn: &mut SqliteConnection, text: &str) -> Vec<String> {
    with_handle!(conn, |db| {
        let mut stmt = null_mut();
        let mut tail: *const c_char = null();
        let rc = ffi::sqlite3_prepare_v2(db, text.as_ptr().cast(), text.len() as c_int, &mut stmt, &mut tail);
        let mut names = Vec::new();
        if rc == ffi::SQLITE_OK && !stmt.is_null() {
            for i in 0..ffi::sqlite3_column_count(stmt) {
                let name = ffi::sqlite3_column_name(stmt, i);
                names.push(if name.is_null() { String::new() } else { CStr::from_ptr(name).to_string_lossy().into_owned() });
            }
        }
        ffi::sqlite3_finalize(stmt);
        names
    })
    .unwrap_or_default()
}

/// A REAL as text, telling it from an integer: `1.0`, not `1`.
fn real_text(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "Inf" } else { "-Inf" }.into();
    }
    // Debug is the shortest text that reads back as the same value.
    format!("{value:?}")
}

/// A row's values as text, by each value's own storage class: a column of
/// mixed classes shows each value as it is. BLOBs show their size.
pub(crate) fn row_text(row: &SqliteRow) -> Vec<Option<String>> {
    (0..row.len())
        .map(|i| {
            let value = row.try_get_raw(i).ok()?;
            if value.is_null() {
                return None;
            }
            let class = value.type_info().name().to_string();
            Some(match class.as_str() {
                "INTEGER" => <i64 as Decode<Sqlite>>::decode(value).map_or_else(|e| e.to_string(), |n| n.to_string()),
                "REAL" => <f64 as Decode<Sqlite>>::decode(value).map_or_else(|e| e.to_string(), real_text),
                "BLOB" => {
                    let bytes = <Vec<u8> as Decode<Sqlite>>::decode(value).unwrap_or_default();
                    format!("(BLOB, {} bytes)", bytes.len())
                }
                // Text that isn't valid UTF-8 still shows.
                _ => <Vec<u8> as Decode<Sqlite>>::decode(value).map_or_else(|e| e.to_string(), |b| String::from_utf8_lossy(&b).into_owned()),
            })
        })
        .collect()
}

/// Ends the transaction on purpose, rather than losing it to an error or Stop.
fn ends_transaction(effect: TxEffect) -> bool {
    matches!(effect, TxEffect::Commit { .. } | TxEffect::Rollback { .. } | TxEffect::Release)
}

const LOST: &str = "The connection to the file was closed. An open transaction was rolled back, and temp tables, PRAGMA settings and typed ATTACHes are gone.";

impl QuerySession {
    pub fn new(connection_id: &str) -> Self {
        Self {
            connection_id: connection_id.to_string(),
            live: Default::default(),
            running: Default::default(),
            stop: Default::default(),
            limit: Default::default(),
            closed: AtomicBool::new(false),
        }
    }

    async fn open(&self, config: &ConnectionConfig) -> Result<Live, String> {
        let mut conn = crate::connections::sqlite::connect(config).await?;
        let (stop, limit) = (self.stop.clone(), self.limit.clone());
        conn.lock_handle()
            .await
            .map_err(|e| e.to_string())?
            .set_progress_handler(1000, move || !stop.load(Ordering::SeqCst) && !limit.load(Ordering::SeqCst));
        Ok(Live { conn, tx: TxState::Idle })
    }

    /// Runs what `request` selects, reporting through `emit`. An `Err` means
    /// nothing ran and no events were sent; otherwise `RunDone` comes last.
    pub async fn run(&self, request: RunRequest<'_>, emit: impl Fn(QueryEvent)) -> Result<(), String> {
        let statements = scanner::select(request.sql, request.scope, Dialect::Sqlite);
        if statements.is_empty() {
            return Err("There's no SQL to run here.".into());
        }
        let mut live = self.live.try_lock().map_err(|_| "A query is already running in this tab.")?;
        self.stop.store(false, Ordering::SeqCst);
        if live.is_none() {
            *live = Some(self.open(request.config).await?);
        }
        let session = live.as_mut().expect("just opened");
        *self.running.lock().unwrap() = Some(request.run_id);

        let offsets = Offsets::new(request.sql);
        let utf16 = |start: usize, end: usize| TextRange { from: offsets.to_utf16(start), to: offsets.to_utf16(end) };
        let total = statements.len();
        let mut stopped = false;
        let mut session_lost = None;

        for (index, statement) in statements.iter().enumerate() {
            if self.stop.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                stopped = true;
                break;
            }
            let range = utf16(statement.range.start, statement.range.end);
            emit(QueryEvent::StatementStarted { index, total, range });
            let text = &request.sql[statement.range.clone()];
            let began = Instant::now();
            let before = session.tx;
            let run = self.execute(session, text, statement.info).await;
            let elapsed_ms = began.elapsed().as_millis() as u64;

            let after = autocommit(&mut session.conn).await;
            let mut outcome = StatementOutcome {
                index,
                range,
                sql: text.to_string(),
                elapsed_ms,
                rows_affected: run.rows_affected,
                result: run.result,
                error: None,
                cancelled: false,
                notices: Vec::new(),
                note: None,
                tx: before,
                changes_catalog: statement.info.changes_catalog,
            };
            let Some(after) = after.filter(|_| !matches!(run.failure, Some(Failure::Lost(_)))) else {
                outcome.error = Some(match run.failure {
                    Some(Failure::Lost(error)) => *error,
                    _ => QueryError { message: "The connection stopped responding.".into(), code: None, detail: None, hint: None, position: None },
                });
                outcome.tx = TxState::Idle;
                session_lost = Some(format!("{LOST} The last statement's outcome is unknown."));
                emit(QueryEvent::StatementFinished { outcome: Box::new(outcome) });
                break;
            };
            session.tx = if after { TxState::Idle } else { TxState::Open };
            let lost_transaction = before == TxState::Open && session.tx == TxState::Idle && !ends_transaction(statement.info.tx);

            let failed = run.failure.is_some();
            match run.failure {
                None | Some(Failure::Lost(_)) => {
                    if lost_transaction {
                        outcome.note = Some("The open transaction was rolled back.".into());
                    }
                }
                Some(Failure::Stopped) => {
                    stopped = true;
                    outcome.cancelled = true;
                    if lost_transaction {
                        outcome.note = Some("Stop rolled back the open transaction.".into());
                    }
                }
                Some(Failure::Database(error, offset)) => {
                    let mut error = *error;
                    error.position = offset.map(|o| offsets.to_utf16(statement.range.start + o.min(text.len())));
                    outcome.error = Some(error);
                    if lost_transaction {
                        outcome.note = Some("The error rolled back the open transaction.".into());
                    }
                }
            }
            outcome.tx = session.tx;
            emit(QueryEvent::StatementFinished { outcome: Box::new(outcome) });
            if stopped || (failed && !request.continue_on_error) {
                break;
            }
        }

        let tx = if session_lost.is_some() { TxState::Idle } else { session.tx };
        *self.running.lock().unwrap() = None;
        if session_lost.is_some() {
            *live = None;
        }
        emit(QueryEvent::RunDone { tx, stopped, session_lost });
        Ok(())
    }

    /// Runs one statement, always reading its stream to the end.
    async fn execute(&self, session: &mut Live, text: &str, info: Info) -> Executed {
        let in_transaction = session.tx != TxState::Idle;
        let mut out = Executed::default();
        let mut result = ResultSet::default();
        let mut kept_bytes = 0;
        let mut seen_rows: u64 = 0;
        let mut changes = 0;
        let mut failure = None;
        self.limit.store(false, Ordering::SeqCst);

        let mut stream = sqlx::raw_sql(AssertSqlSafe(text)).fetch_many(&mut session.conn);
        while let Some(item) = stream.next().await {
            match item {
                Ok(Either::Left(done)) => changes = done.rows_affected(),
                Ok(Either::Right(row)) => {
                    seen_rows += 1;
                    if seen_rows == 1 {
                        result.columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                    }
                    if result.truncated {
                        continue;
                    }
                    if result.rows.len() < MAX_ROWS && kept_bytes < MAX_BYTES {
                        let values = row_text(&row);
                        kept_bytes += values.iter().flatten().map(String::len).sum::<usize>();
                        result.rows.push(values);
                        continue;
                    }
                    result.truncated = true;
                    // Interrupting a write, or anything inside a transaction,
                    // would undo work. Those read on instead.
                    if info.plain_read && !in_transaction {
                        self.limit.store(true, Ordering::SeqCst);
                    }
                }
                // The error ends the stream; keep reading to be sure of it.
                Err(e) => failure = Some(e),
            }
        }
        drop(stream);
        let limited = self.limit.swap(false, Ordering::SeqCst);

        // `changes()` is the last write's count, so a read reports its rows.
        out.rows_affected = Some(if info.writes_rows { changes } else { seen_rows });
        match failure.as_ref().map(|e| (e, database_error(e))) {
            None => {}
            Some((_, Some((_, code)))) if code & 0xff == INTERRUPTED && limited => result.cancelled_at_limit = true,
            Some((_, Some((_, code)))) if code & 0xff == INTERRUPTED && self.stop.load(Ordering::SeqCst) => {
                out.rows_affected = None;
                out.failure = Some(Failure::Stopped);
            }
            Some((_, Some((error, _)))) => {
                out.rows_affected = None;
                let offset = error_offset(&mut session.conn).await;
                out.failure = Some(Failure::Database(Box::new(error), offset));
            }
            Some((e, None)) => {
                out.rows_affected = None;
                out.failure = Some(Failure::Lost(Box::new(QueryError { message: e.to_string(), code: None, detail: None, hint: None, position: None })));
            }
        }
        if out.failure.is_none() && seen_rows == 0 && info.may_return_rows {
            result.columns = columns_of(&mut session.conn, text).await;
        }
        if !result.columns.is_empty() {
            out.result = Some(result);
        }
        out
    }

    /// Stop: interrupts the Run `run_id`'s current statement and ends the Run.
    pub fn cancel(&self, run_id: u64) {
        if *self.running.lock().unwrap() == Some(run_id) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Commits or rolls back the open transaction, for the close prompt. The
    /// transaction is over afterwards either way.
    pub async fn end(&self, commit: bool) -> Result<(), String> {
        let mut live = self.live.try_lock().map_err(|_| "A query is running in this tab.")?;
        let Some(session) = live.as_mut() else { return Ok(()) };
        if autocommit(&mut session.conn).await != Some(false) {
            session.tx = TxState::Idle;
            return Ok(());
        }
        self.stop.store(false, Ordering::SeqCst);
        let sql = if commit { "COMMIT" } else { "ROLLBACK" };
        let result = sqlx::raw_sql(sql).execute(&mut session.conn).await;
        let error = result.err().map(|e| database_error(&e).map_or_else(|| e.to_string(), |(error, _)| error.message));
        if autocommit(&mut session.conn).await == Some(false) {
            // A COMMIT that waited out another connection's lock leaves the transaction open.
            let _ = sqlx::raw_sql("ROLLBACK").execute(&mut session.conn).await;
        }
        session.tx = TxState::Idle;
        match error {
            None => Ok(()),
            Some(message) if commit => Err(format!("{message}\n\nThe transaction was rolled back.")),
            Some(message) => Err(message),
        }
    }

    /// The tab closed: stops what's running and closes the connection, which
    /// rolls back any transaction.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        if let Some(session) = self.live.lock().await.take() {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, session.conn.close()).await;
        }
    }
}

/// What one statement did.
#[derive(Default)]
struct Executed {
    rows_affected: Option<u64>,
    result: Option<ResultSet>,
    failure: Option<Failure>,
}

enum Failure {
    Stopped,
    /// SQLite's error, and the byte offset in the statement it points at.
    Database(Box<QueryError>, Option<usize>),
    /// The connection is gone.
    Lost(Box<QueryError>),
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::connections::model::sample_sqlite;
    use crate::connections::sqlite::tests::make_db;

    struct Tab {
        _dir: tempfile::TempDir,
        config: ConnectionConfig,
        session: Arc<QuerySession>,
        runs: std::sync::atomic::AtomicU64,
    }

    /// What a Run reported: each statement's outcome, and how it ended.
    struct Ran {
        outcomes: Vec<StatementOutcome>,
        tx: TxState,
        stopped: bool,
    }

    impl Ran {
        fn rows(&self, i: usize) -> Vec<Vec<Option<String>>> {
            self.outcomes[i].result.as_ref().expect("a result").rows.clone()
        }
        fn error(&self, i: usize) -> &QueryError {
            self.outcomes[i].error.as_ref().expect("an error")
        }
    }

    async fn tab(sql: &str) -> Tab {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.db");
        make_db(&path, sql).await;
        let config = sample_sqlite("s", &path.to_string_lossy());
        Tab { _dir: dir, config, session: Arc::new(QuerySession::new("s")), runs: Default::default() }
    }

    impl Tab {
        async fn run_with(&self, sql: &str, continue_on_error: bool) -> Ran {
            let events = Mutex::new(Vec::new());
            let run_id = self.runs.fetch_add(1, Ordering::SeqCst);
            let request = RunRequest { run_id, config: &self.config, sql, scope: Scope::All, continue_on_error };
            self.session.run(request, |e| events.lock().unwrap().push(e)).await.unwrap();
            let mut ran = Ran { outcomes: Vec::new(), tx: TxState::Idle, stopped: false };
            for event in events.into_inner().unwrap() {
                match event {
                    QueryEvent::StatementFinished { outcome } => ran.outcomes.push(*outcome),
                    QueryEvent::RunDone { tx, stopped, session_lost } => {
                        assert_eq!(session_lost, None);
                        (ran.tx, ran.stopped) = (tx, stopped);
                    }
                    QueryEvent::StatementStarted { .. } => {}
                }
            }
            ran
        }

        async fn run(&self, sql: &str) -> Ran {
            self.run_with(sql, false).await
        }
    }

    const SLOW: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000000) SELECT count(*) FROM n";

    #[tokio::test]
    async fn values_show_as_their_storage_class_and_reads_count_their_rows() {
        let tab = tab("CREATE TABLE t (v); INSERT INTO t VALUES (1), (1.0), (0.1), ('text'), (x'0102'), (NULL), (-9223372036854775808);").await;
        let ran = tab.run("INSERT INTO t VALUES (2); SELECT v, typeof(v) FROM t; SELECT * FROM t WHERE 0; CREATE TABLE u (a);").await;
        assert_eq!(ran.outcomes[0].rows_affected, Some(1));
        let shown: Vec<_> = ran.rows(1).into_iter().map(|r| r[0].clone()).collect();
        assert_eq!(shown, [Some("1"), Some("1.0"), Some("0.1"), Some("text"), Some("(BLOB, 2 bytes)"), None, Some("-9223372036854775808"), Some("2")].map(|v| v.map(String::from)));
        assert_eq!(ran.outcomes[1].rows_affected, Some(8), "a read counts its rows, not the INSERT before it");
        assert_eq!(ran.outcomes[2].result.as_ref().unwrap().columns, ["v"], "an empty result still has its columns");
        assert_eq!(ran.outcomes[2].rows_affected, Some(0));
        assert!(ran.outcomes[3].result.is_none() && ran.outcomes[3].changes_catalog);
    }

    #[tokio::test]
    async fn the_transaction_state_is_the_connections() {
        let tab = tab("CREATE TABLE t (id INTEGER PRIMARY KEY, u UNIQUE);
            CREATE TABLE log (x);
            CREATE TRIGGER no AFTER INSERT ON log WHEN new.x = 'no' BEGIN SELECT RAISE(ROLLBACK, 'refused'); END;").await;
        let states = |ran: &Ran| ran.outcomes.iter().map(|o| o.tx).collect::<Vec<_>>();
        use TxState::{Idle, Open};

        let ran = tab.run_with("BEGIN IMMEDIATE; INSERT INTO t VALUES (1, 'a'); INSERT INTO t VALUES (2, 'a'); INSERT INTO t VALUES (3, 'c'); END", true).await;
        assert_eq!(states(&ran), [Open, Open, Open, Open, Idle], "a constraint error leaves the transaction open");
        assert!(ran.outcomes[2].error.is_some() && ran.outcomes[2].note.is_none());

        let ran = tab.run("SAVEPOINT a; SAVEPOINT b; RELEASE b; ROLLBACK TO a; RELEASE a").await;
        assert_eq!(states(&ran), [Open, Open, Open, Open, Idle], "SAVEPOINT starts one, releasing the outermost ends it");

        let ran = tab.run("BEGIN; INSERT INTO t VALUES (4, 'd'); INSERT INTO log VALUES ('no')").await;
        assert_eq!(states(&ran), [Open, Open, Idle]);
        assert_eq!(ran.error(2).message, "refused");
        assert_eq!(ran.outcomes[2].note.as_deref(), Some("The error rolled back the open transaction."));
        assert_eq!(ran.tx, Idle);
        assert_eq!(tab.run("SELECT count(*) FROM t").await.rows(0), [[Some("2".to_string())]], "the rolled back insert is gone");

        // The close prompt's Commit and Rollback.
        tab.run("BEGIN; INSERT INTO t VALUES (5, 'e')").await;
        tab.session.end(true).await.unwrap();
        tab.run("BEGIN; INSERT INTO t VALUES (6, 'f')").await;
        tab.session.end(false).await.unwrap();
        assert_eq!(tab.run("SELECT group_concat(id) FROM t").await.rows(0), [[Some("1,3,5".to_string())]]);
    }

    #[tokio::test]
    async fn errors_point_into_the_script() {
        let tab = tab("CREATE TABLE t (x);").await;
        let script = "SELECT 1;\nSELECT * FROM t WHERE x = = 1;";
        let ran = tab.run(script).await;
        let error = ran.error(1);
        assert!(error.message.contains("syntax error"), "{}", error.message);
        assert_eq!(error.code.as_deref(), Some("1"));
        assert_eq!(error.position, Some(script.find("= 1").unwrap()));
        // Positions are UTF-16, and some errors have none.
        let ran = tab.run("SELECT 'é😀' ;; SELECT * FROM missing").await;
        assert_eq!(ran.error(1).position, None);
        let ran = tab.run("SELECT 'é😀', = 1").await;
        assert_eq!(ran.error(0).position, Some("SELECT 'é😀', ".encode_utf16().count()));
    }

    #[tokio::test]
    async fn a_run_stops_at_the_first_error_unless_told_to_go_on() {
        let tab = tab("CREATE TABLE t (x);").await;
        assert_eq!(tab.run("SELECT bad; SELECT 1").await.outcomes.len(), 1);
        assert_eq!(tab.run_with("SELECT bad; SELECT 1", true).await.outcomes.len(), 2);
    }

    #[tokio::test]
    async fn limits_stop_a_plain_read_and_let_a_transaction_read_on() {
        let tab = tab("").await;
        let many = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50000) SELECT i FROM n";
        let ran = tab.run(many).await;
        let result = ran.outcomes[0].result.as_ref().unwrap();
        assert_eq!(result.rows.len(), MAX_ROWS);
        assert!(result.truncated && result.cancelled_at_limit);
        assert!(ran.outcomes[0].error.is_none());

        let ran = tab.run(&format!("BEGIN; {many}; COMMIT")).await;
        let result = ran.outcomes[1].result.as_ref().unwrap();
        assert!(result.truncated && !result.cancelled_at_limit);
        assert_eq!(ran.outcomes[1].rows_affected, Some(50000), "read to the end inside a transaction");
        assert_eq!(ran.tx, TxState::Idle);
    }

    #[tokio::test]
    async fn stop_interrupts_the_statement_and_ends_the_run() {
        let tab = Arc::new(tab("CREATE TABLE t (x); INSERT INTO t VALUES (1);").await);
        let stopper = {
            let tab = tab.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                tab.session.cancel(0);
            })
        };
        let began = Instant::now();
        let ran = tab.run(&format!("{SLOW}; SELECT 1")).await;
        stopper.await.unwrap();
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(ran.stopped && ran.outcomes.len() == 1 && ran.outcomes[0].cancelled);
        assert_eq!(tab.run("SELECT 2").await.rows(0), [[Some("2".to_string())]], "the next Run isn't stopped");

        // A write inside a transaction loses the transaction.
        let stopper = {
            let tab = tab.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                tab.session.cancel(2);
            })
        };
        let ran = tab.run(&format!("BEGIN; INSERT INTO t VALUES (2); INSERT INTO t {SLOW}")).await;
        stopper.await.unwrap();
        assert_eq!(ran.outcomes[2].note.as_deref(), Some("Stop rolled back the open transaction."));
        assert_eq!(ran.tx, TxState::Idle);
        assert_eq!(tab.run("SELECT count(*) FROM t").await.rows(0), [[Some("1".to_string())]]);
    }

    #[tokio::test]
    async fn the_tab_keeps_its_connections_state() {
        let tab = tab("").await;
        let other = tab._dir.path().join("other.db");
        make_db(&other, "CREATE TABLE o (a); INSERT INTO o VALUES ('there');").await;
        tab.run(&format!("CREATE TEMP TABLE scratch (a); INSERT INTO scratch VALUES (1); ATTACH '{}' AS typed; PRAGMA foreign_keys = OFF", other.display())).await;
        let ran = tab.run("SELECT count(*) FROM scratch; SELECT a FROM typed.o; PRAGMA foreign_keys").await;
        assert_eq!(ran.rows(0), [[Some("1".to_string())]]);
        assert_eq!(ran.rows(1), [[Some("there".to_string())]]);
        assert_eq!(ran.rows(2), [[Some("0".to_string())]]);
        tab.session.close().await;
    }

    #[tokio::test]
    async fn a_write_blocked_by_another_writer_says_why() {
        let first = tab("CREATE TABLE t (a);").await;
        let second = Tab { _dir: tempfile::tempdir().unwrap(), config: first.config.clone(), session: Arc::new(QuerySession::new("s")), runs: Default::default() };
        assert_eq!(first.run("BEGIN IMMEDIATE").await.tx, TxState::Open);
        let ran = second.run("INSERT INTO t VALUES (1)").await;
        let error = ran.error(0);
        assert_eq!(error.code.as_deref(), Some("5"));
        assert!(error.hint.as_deref().is_some_and(|h| h.contains("write transaction")), "{error:?}");
        first.session.end(false).await.unwrap();
        assert_eq!(second.run("INSERT INTO t VALUES (1)").await.outcomes[0].rows_affected, Some(1));
    }

    #[tokio::test]
    async fn closing_the_tab_stops_a_running_statement() {
        let tab = Arc::new(tab("").await);
        let running = {
            let tab = tab.clone();
            tokio::spawn(async move { tab.run(SLOW).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        let began = Instant::now();
        tab.session.close().await;
        assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
        let ran = tokio::time::timeout(Duration::from_secs(2), running).await.expect("the run ended").unwrap();
        assert!(ran.outcomes[0].cancelled);
    }

    #[tokio::test]
    async fn the_profiles_attached_databases_are_there() {
        let mut tab = tab("CREATE TABLE t (a); INSERT INTO t VALUES ('main');").await;
        let other = tab._dir.path().join("other.db");
        make_db(&other, "CREATE TABLE t (a); INSERT INTO t VALUES ('other');").await;
        tab.config.attached = vec![crate::connections::model::AttachedDatabase { alias: "other".into(), path: other.to_string_lossy().into() }];
        let ran = tab.run("SELECT a FROM t; SELECT a FROM other.t").await;
        assert_eq!((ran.rows(0), ran.rows(1)), (vec![vec![Some("main".to_string())]], vec![vec![Some("other".to_string())]]));
    }
}
