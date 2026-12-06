//! A data tab's SQLite session: the same model as `session_postgres.rs` (an
//! optional user transaction held on one pooled connection, every operation
//! in a scope of its own), with SQLite's differences:
//!
//! - Begin Transaction is `BEGIN IMMEDIATE`, so a file another connection is
//!   writing to fails at Begin, after `busy_timeout`, not at the first edit.
//! - Stop and timeouts are a progress handler, installed for each scope and
//!   removed after it. It doesn't shorten a wait for another connection's lock.
//! - Interrupting a write inside a transaction rolls the whole transaction
//!   back, and so can some errors (`RAISE(ROLLBACK)`), so each scope checks
//!   `sqlite3_get_autocommit` when it closes and reports a lost transaction.
//! - Reads set `PRAGMA query_only` for their scope.

use std::ffi::{CStr, c_char, c_int};
use std::ptr::{NonNull, null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use libsqlite3_sys as ffi;
use sqlx::pool::PoolConnection;
use sqlx::{Sqlite, SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, MutexGuard};

pub use super::session_postgres::CANCELLED;

/// Starts an error that means the user's transaction is gone, so the tab
/// leaves its transaction state. The text after it is for the user.
pub const TX_ENDED_MARKER: &str = "[tx-ended] ";
/// Starts an error from a lock another connection holds. The UI adds the
/// huxdb tabs that hold a transaction on the same connection.
pub const LOCKED_MARKER: &str = "[locked] ";

/// What an interrupted statement was stopped for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// Stop.
    Cancelled,
    /// The scope's deadline passed.
    TimedOut,
}

/// An error from a statement in a scope: the user's text, or why the
/// progress handler stopped it.
#[derive(Debug, PartialEq, Eq)]
pub enum OpError {
    Stopped(Stopped),
    Failed(String),
}

impl From<String> for OpError {
    fn from(message: String) -> Self {
        OpError::Failed(message)
    }
}

impl OpError {
    /// As the UI shows it: Stop is [`CANCELLED`]; a timeout gets `timeout_text`.
    pub fn text(self, timeout_text: &str) -> String {
        match self {
            OpError::Stopped(Stopped::Cancelled) => CANCELLED.to_string(),
            OpError::Stopped(Stopped::TimedOut) => timeout_text.to_string(),
            OpError::Failed(message) => message,
        }
    }
}

/// SQLite's message, without sqlx's wrapping; a lock error gets [`LOCKED_MARKER`].
pub fn err(e: sqlx::Error) -> String {
    match e.as_database_error() {
        Some(db) => {
            // SQLITE_BUSY (5) and SQLITE_LOCKED (6), with extended codes.
            let code = db.code().and_then(|c| c.parse::<i32>().ok()).unwrap_or(0);
            if matches!(code & 0xff, 5 | 6) {
                format!("{LOCKED_MARKER}The database is locked by another tab or program.")
            } else {
                db.message().to_string()
            }
        }
        None => e.to_string(),
    }
}

/// The text of an error without its lock marker, for a message that leads with another.
fn strip_locked(error: &str) -> &str {
    error.strip_prefix(LOCKED_MARKER).unwrap_or(error)
}

fn is_interrupt(e: &sqlx::Error) -> bool {
    e.as_database_error().and_then(|db| db.code()).and_then(|c| c.parse::<i32>().ok()).is_some_and(|c| c & 0xff == 9)
}

async fn execute(conn: &mut SqliteConnection, sql: &'static str) -> Result<(), String> {
    sqlx::raw_sql(sql).execute(conn).await.map(drop).map_err(err)
}

/// Whether the connection is outside any transaction.
async fn autocommit(conn: &mut SqliteConnection) -> Result<bool, String> {
    let mut handle = conn.lock_handle().await.map_err(err)?;
    // SAFETY: the handle is locked, so the connection is open and idle.
    Ok(unsafe { ffi::sqlite3_get_autocommit(handle.as_raw_handle().as_ptr()) } != 0)
}

/// The S5 guard, for SQL that carries the user's text: it must be exactly one
/// statement, as SQLite's own parser sees it, and SQLite must report it as
/// read-only. sqlx would run a second statement after the first, and
/// `VACUUM INTO` writes a file even over a read-only connection, so neither
/// `query_only` nor a read-only connection is enough alone.
pub async fn check_single_read(conn: &mut SqliteConnection, sql: &str) -> Result<(), String> {
    const REFUSED: &str = "Only a single query that changes nothing can run here.";
    let mut handle = conn.lock_handle().await.map_err(err)?;
    let db = handle.as_raw_handle();
    let (read_only, rest) = prepare_one(db, sql)?.ok_or("The query is empty.")?;
    if !read_only {
        return Err(REFUSED.into());
    }
    // Whitespace and comments prepare to no statement; anything else is a second one.
    if !rest.trim().is_empty() && prepare_one(db, rest).map_or(true, |s| s.is_some()) {
        return Err(REFUSED.into());
    }
    Ok(())
}

/// Prepares the first statement of `sql` and finalizes it: whether it's
/// read-only and the text after it, or `None` if there is no statement.
fn prepare_one(db: NonNull<ffi::sqlite3>, sql: &str) -> Result<Option<(bool, &str)>, String> {
    let mut stmt = null_mut();
    let mut tail: *const c_char = null();
    // SAFETY: `db` is a locked, open connection; `sql` outlives the call and
    // its length is given, so it needn't end in NUL; `tail` points into it.
    unsafe {
        let rc = ffi::sqlite3_prepare_v2(db.as_ptr(), sql.as_ptr().cast(), sql.len() as c_int, &mut stmt, &mut tail);
        if rc != ffi::SQLITE_OK {
            let message = CStr::from_ptr(ffi::sqlite3_errmsg(db.as_ptr())).to_string_lossy().into_owned();
            return Err(message);
        }
        if stmt.is_null() {
            return Ok(None);
        }
        let read_only = ffi::sqlite3_stmt_readonly(stmt) != 0;
        ffi::sqlite3_finalize(stmt);
        let consumed = (tail as usize).saturating_sub(sql.as_ptr() as usize).min(sql.len());
        Ok(Some((read_only, sql.get(consumed..).unwrap_or(""))))
    }
}

/// The connection an open transaction runs on.
struct Held {
    conn: PoolConnection<Sqlite>,
    /// The transaction was ended, so the connection can go back to the pool.
    ended: bool,
}

impl Drop for Held {
    fn drop(&mut self) {
        if !self.ended {
            self.conn.close_on_drop();
        }
    }
}

/// One tab's session. Operations on it run one at a time.
pub struct SqliteSession {
    pub connection_id: String,
    held: Mutex<Option<Held>>,
    /// Stop: read by the progress handler of the running operation.
    cancel: Arc<AtomicBool>,
    /// An operation is running, so Stop has something to stop.
    running: AtomicBool,
}

impl SqliteSession {
    pub fn new(connection_id: &str) -> Self {
        Self { connection_id: connection_id.to_string(), held: Mutex::new(None), cancel: Default::default(), running: AtomicBool::new(false) }
    }

    /// Begins a write transaction on a connection the session keeps until
    /// [`end`](Self::end). Waits up to `busy_timeout` for another writer.
    pub async fn begin(&self, pool: &SqlitePool) -> Result<(), String> {
        let mut held = self.held.lock().await;
        if held.is_some() {
            return Err("A transaction is already open.".into());
        }
        let mut conn = pool.acquire().await.map_err(err)?;
        execute(&mut conn, "BEGIN IMMEDIATE").await?;
        *held = Some(Held { conn, ended: false });
        Ok(())
    }

    /// Commits or rolls back the open transaction and releases its connection.
    /// The transaction is gone afterwards even if COMMIT fails.
    pub async fn end(&self, commit: bool) -> Result<(), String> {
        let mut held = self.held.lock().await;
        let Some(mut h) = held.take() else {
            return Err("No transaction is open.".into());
        };
        if let Err(e) = execute(&mut h.conn, if commit { "COMMIT" } else { "ROLLBACK" }).await {
            // Dropping `h` closes the connection, which rolls back what's left.
            return Err(format!("{TX_ENDED_MARKER}{}\n\nThe transaction was rolled back.", strip_locked(&e)));
        }
        h.ended = true;
        Ok(())
    }

    /// A connection for one operation: the transaction's, if one is open,
    /// otherwise one from `pool`. Waits for the session's previous operation.
    pub async fn lease(&self, pool: &SqlitePool) -> Result<Lease<'_>, String> {
        let guard = self.held.lock().await;
        let pooled = match guard.as_ref() {
            Some(_) => None,
            None => Some(pool.acquire().await.map_err(err)?),
        };
        self.cancel.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        Ok(Lease { guard, pooled, session: self, scope: None })
    }

    /// Stop: interrupts the running operation, which fails with [`CANCELLED`].
    pub fn cancel(&self) {
        if self.running.load(Ordering::SeqCst) {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// An open scope: what to undo when it closes.
struct Scope {
    read: bool,
    deadline: Option<Instant>,
}

/// A connection leased by [`SqliteSession::lease`].
pub struct Lease<'a> {
    guard: MutexGuard<'a, Option<Held>>,
    pooled: Option<PoolConnection<Sqlite>>,
    session: &'a SqliteSession,
    scope: Option<Scope>,
}

impl Lease<'_> {
    /// Whether the user's transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.pooled.is_none()
    }

    pub fn conn(&mut self) -> &mut SqliteConnection {
        match &mut self.pooled {
            Some(conn) => conn,
            None => &mut self.guard.as_mut().expect("lease without a connection").conn,
        }
    }

    /// Opens a scope: a transaction of its own, or a savepoint inside the
    /// user's. A read scope also sets `query_only`. Stop, and `timeout` if
    /// given, interrupt the scope's statements.
    pub async fn open_scope(&mut self, read: bool, timeout: Option<Duration>) -> Result<(), String> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let cancel = self.session.cancel.clone();
        self.conn()
            .lock_handle()
            .await
            .map_err(err)?
            .set_progress_handler(1000, move || !cancel.load(Ordering::SeqCst) && deadline.is_none_or(|d| Instant::now() < d));
        self.scope = Some(Scope { read, deadline });
        // A write takes the write lock first: a deferred BEGIN that reads the
        // table and then writes fails at once in WAL mode if anyone commits between.
        let begin = match (self.in_transaction(), read) {
            (true, _) => "SAVEPOINT huxdb_op",
            (false, true) => "BEGIN",
            (false, false) => "BEGIN IMMEDIATE",
        };
        if let Err(e) = execute(self.conn(), begin).await {
            // Nothing was opened; only the handler needs to come off.
            self.scope = None;
            let removed = self.conn().lock_handle().await.map(|mut handle| handle.remove_progress_handler());
            return Err(if removed.is_ok() { e } else { self.poison(e) });
        }
        if read && let Err(e) = execute(self.conn(), "PRAGMA query_only = ON").await {
            return Err(self.poison(e));
        }
        Ok(())
    }

    /// The connection is in a state the session can't vouch for (a scope that
    /// failed to close, a handler that wouldn't come off): a pooled one is
    /// closed when the lease ends, and the user's transaction is given up,
    /// which closes its connection and so rolls it back.
    fn poison(&mut self, error: String) -> String {
        self.scope = None;
        match &mut self.pooled {
            Some(conn) => {
                conn.close_on_drop();
                error
            }
            None => {
                self.guard.take();
                format!("{TX_ENDED_MARKER}{}\n\nThe open transaction was rolled back, so its earlier changes are gone. Changes not yet committed from this tab stay pending.", strip_locked(&error))
            }
        }
    }

    /// The error of a statement in the scope, telling Stop and the timeout apart.
    pub fn op_error(&self, e: sqlx::Error) -> OpError {
        if is_interrupt(&e) {
            if self.session.cancel.load(Ordering::SeqCst) {
                return OpError::Stopped(Stopped::Cancelled);
            }
            if self.scope.as_ref().and_then(|s| s.deadline).is_some_and(|d| Instant::now() >= d) {
                return OpError::Stopped(Stopped::TimedOut);
            }
        }
        OpError::Failed(err(e))
    }

    /// Ends the scope, keeping its work or undoing it, and removes its progress
    /// handler. If the user's transaction ended under it (an interrupted
    /// write, `RAISE(ROLLBACK)`), the session lets it go and this fails with
    /// [`TX_ENDED_MARKER`].
    pub async fn close_scope(&mut self, keep: bool) -> Result<(), String> {
        let Some(scope) = self.scope.take() else { return Ok(()) };
        // First, while the connection is surely still the lease's.
        if let Err(e) = self.conn().lock_handle().await.map(|mut handle| handle.remove_progress_handler()) {
            // A handler left on it would cut short whatever runs next.
            return Err(self.poison(err(e)));
        }
        match self.end_scope(&scope, keep).await {
            Err(e) if !e.starts_with(TX_ENDED_MARKER) => Err(self.poison(e)),
            ended => ended,
        }
    }

    async fn end_scope(&mut self, scope: &Scope, keep: bool) -> Result<(), String> {
        let open = !autocommit(self.conn()).await?;
        if self.in_transaction() && !open {
            if scope.read {
                execute(self.conn(), "PRAGMA query_only = OFF").await?;
            }
            // Outside any transaction now, so the connection can go back to the pool.
            if let Some(mut held) = self.guard.take() {
                held.ended = true;
            }
            return Err(format!(
                "{TX_ENDED_MARKER}The open transaction was rolled back, so its earlier changes are gone. Changes not yet committed from this tab stay pending."
            ));
        }
        // An interrupted write ends the scope's own transaction; nothing to close then.
        let sql = match (self.in_transaction(), keep) {
            _ if !open => None,
            (true, true) => Some("RELEASE SAVEPOINT huxdb_op"),
            (true, false) => Some("ROLLBACK TO SAVEPOINT huxdb_op; RELEASE SAVEPOINT huxdb_op"),
            (false, true) => Some("COMMIT"),
            (false, false) => Some("ROLLBACK"),
        };
        if let Some(sql) = sql {
            execute(self.conn(), sql).await?;
        }
        if scope.read {
            execute(self.conn(), "PRAGMA query_only = OFF").await?;
        }
        Ok(())
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.session.running.store(false, Ordering::SeqCst);
        // A scope never closed (the operation was dropped mid-way) may leave a
        // pooled connection mid-transaction or with a progress handler.
        if self.scope.is_some()
            && let Some(conn) = &mut self.pooled
        {
            conn.close_on_drop();
        }
    }
}

/// How long [`Lease::open_scope`] gives a filtered page.
pub const PAGE_TIMEOUT: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(60) };
/// How long a row count may run before the pager shows no total.
pub const COUNT_TIMEOUT: Duration = Duration::from_secs(5);
